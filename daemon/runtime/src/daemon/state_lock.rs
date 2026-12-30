use std::path::Path;

use super::{DaemonInstance, LOCK_FILE, STATE_LOCK_WAIT};
use crate::error::DaemonError;
use crate::file_lock::HeldFileLock;
use crate::process;

pub(super) fn acquire_state_lock(state_dir: &Path) -> Result<HeldFileLock, DaemonError> {
    let mut file = akort_daemon_kernel::ipc::open_private_lock_file(state_dir, LOCK_FILE)?;
    // A holder killed before it could unlock leaves the lock to any child it forked until that child execs.
    let deadline = std::time::Instant::now() + STATE_LOCK_WAIT;
    let mut backoff = std::time::Duration::from_millis(5);
    let lock = loop {
        file = match HeldFileLock::try_exclusive(file)? {
            Ok(lock) => break lock,
            Err(busy) => busy,
        };
        if std::time::Instant::now() >= deadline {
            return Err(DaemonError::Invalid(format!(
                "state directory {} is already locked by another akortd instance",
                state_dir.display()
            )));
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(std::time::Duration::from_millis(100));
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        lock.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(lock)
}

/// Holds `akortd.lock` for `akortd --update-preflight`, so a preflight never shares the state directory with a daemon or a recovery.
pub fn acquire_preflight_state_lock(state_dir: &Path) -> Result<HeldFileLock, DaemonError> {
    akort_daemon_updater::updater::activate::acquire_daemon_state_lock(state_dir)
}

/// Refuses an open while an activation holds the update lock or an interrupted one still awaits rollback.
fn check_update_admits_open(state_dir: &Path) -> Result<(), DaemonError> {
    use akort_daemon_updater::updater::activate::{
        UpdateLaunchAction, check_update_lock_for_launch,
    };
    match check_update_lock_for_launch(state_dir)? {
        UpdateLaunchAction::NormalBoot | UpdateLaunchAction::RecoverForward(_) => Ok(()),
        UpdateLaunchAction::RecoverRollback(_) => Err(DaemonError::Invalid(
            "an interrupted update must be rolled back before akortd opens the state directory"
                .into(),
        )),
    }
}

/// Takes `akortd.lock` between two update-lock checks, so an activation that began while this open waited still wins.
pub(super) fn lock_state_dir_for_open(
    state_dir: &Path,
    acquire: impl FnOnce(&Path) -> Result<HeldFileLock, DaemonError>,
) -> Result<HeldFileLock, DaemonError> {
    check_update_admits_open(state_dir)?;
    let lock = acquire(state_dir)?;
    check_update_admits_open(state_dir)?;
    Ok(lock)
}

/// Swaps the lock file's record of live daemon processes for `current` plus every predecessor not yet proven gone;
/// the lock is released before its process exits, so the next holder must verify each one.
pub(super) fn record_store_owner(
    mut file: &std::fs::File,
    current: Option<&DaemonInstance>,
) -> Result<Vec<DaemonInstance>, DaemonError> {
    use std::io::{Read, Seek, Write};
    let mut recorded = String::new();
    file.read_to_string(&mut recorded)?;
    let mut predecessors: Vec<DaemonInstance> = recorded
        .lines()
        .filter_map(DaemonInstance::parse)
        .filter(|instance| !instance.verifiably_gone(&process::ProcfsHost))
        .collect();
    predecessors.dedup();
    let mut owners = predecessors.clone();
    owners.extend(
        current
            .filter(|current| !predecessors.contains(current))
            .cloned(),
    );
    let record: String = owners
        .iter()
        .map(|owner| format!("{}\n", owner.encode()))
        .collect();
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(record.as_bytes())?;
    file.sync_data()?;
    Ok(predecessors)
}
