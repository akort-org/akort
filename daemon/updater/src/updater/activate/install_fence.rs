//! The install folder's two OS locks, which keep daemons that share the folder out of each other's updates.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::bundle;
use crate::error::DaemonError;
use crate::file_lock::HeldFileLock;

/// Held exclusively by whoever stages, sweeps, swaps or settles the installed binaries.
pub const INSTALL_UPDATE_LOCK_FILE: &str = ".akort-update.lock";
/// Held shared by every running akortd of the folder, and exclusively by an update.
pub const INSTALL_IN_USE_LOCK_FILE: &str = ".akort-in-use.lock";

const BOOT_WAIT: Duration = Duration::from_secs(30);

/// A bounded wait that doubles its pauses from 5 ms up to 250 ms.
pub(super) struct Backoff {
    deadline: Instant,
    pause: Duration,
}

impl Backoff {
    pub(super) fn new(limit: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit,
            pause: Duration::from_millis(5),
        }
    }

    /// Sleeps once; false when the time is up.
    pub(super) fn pause(&mut self) -> bool {
        if Instant::now() >= self.deadline {
            return false;
        }
        std::thread::sleep(self.pause);
        self.pause = (self.pause * 2).min(Duration::from_millis(250));
        true
    }
}

/// The folder a binary is installed in.
pub(super) fn install_dir(binary: &Path) -> Result<PathBuf, DaemonError> {
    match binary.parent() {
        Some(dir) if dir.as_os_str().is_empty() => Ok(PathBuf::from(".")),
        Some(dir) => Ok(dir.to_path_buf()),
        None => Err(DaemonError::Invalid(format!(
            "{} has no parent folder",
            binary.display()
        ))),
    }
}

/// Whether the folder refused a write, as a package manager's folder does.
pub(super) fn is_unwritable(error: &DaemonError) -> bool {
    matches!(
        error,
        DaemonError::Io(error)
            if matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem)
    )
}

pub(super) fn cannot_update_here(dir: &Path) -> DaemonError {
    DaemonError::Invalid(format!(
        "Akort can't update itself here because {} is not writable. Update it with the tool that installed it.",
        dir.display()
    ))
}

#[derive(Default)]
struct Held {
    update: Option<HeldFileLock>,
    in_use: Option<HeldFileLock>,
    /// Whether `in_use` is held exclusively rather than shared.
    exclusive: bool,
}

/// This process's hold on one install folder; dropping it releases both locks.
pub struct InstallFence {
    dir: PathBuf,
    held: Mutex<Held>,
}

impl InstallFence {
    /// A fence for the folder of `binary` that holds no lock yet.
    pub fn for_binary(binary: &Path) -> Result<Arc<Self>, DaemonError> {
        Ok(Arc::new(Self {
            dir: install_dir(binary)?,
            held: Mutex::default(),
        }))
    }

    /// Boot steps 1, 2 and 4: takes the in-use lock shared and settles an interrupted update found in the folder.
    ///
    /// Blocks for up to 30 s while an update holds the folder. In a folder this user cannot write to, which has no
    /// interrupted update, it logs `install_fence_unavailable` and returns a fence without a lock.
    pub fn enter(binary: &Path) -> Result<Arc<Self>, DaemonError> {
        Self::enter_within(binary, BOOT_WAIT)
    }

    pub(super) fn enter_within(binary: &Path, limit: Duration) -> Result<Arc<Self>, DaemonError> {
        let fence = Self::for_binary(binary)?;
        let mut wait = Backoff::new(limit);
        loop {
            match fence.try_share() {
                Ok(true) => {
                    if !bundle::journal_exists(&fence.dir)? {
                        return Ok(fence);
                    }
                    fence.release();
                    if fence.try_own()? {
                        bundle::settle_interrupted(&fence)?;
                        fence.release();
                        continue;
                    }
                }
                Ok(false) => {}
                Err(error) if is_unwritable(&error) => {
                    if bundle::journal_exists(&fence.dir)? {
                        return Err(DaemonError::Invalid(format!(
                            "an Akort update in {} was interrupted and cannot be finished, because the folder is not writable",
                            fence.dir.display()
                        )));
                    }
                    tracing::warn!(
                        code = "install_fence_unavailable",
                        dir = %fence.dir.display(),
                        %error,
                        "the install folder is not writable; running without its in-use lock"
                    );
                    return Ok(fence);
                }
                Err(error) => return Err(error),
            }
            if !wait.pause() {
                return Err(DaemonError::Invalid(format!(
                    "The Akort installation in {} is being updated.",
                    fence.dir.display()
                )));
            }
        }
    }

    /// Takes both locks exclusively to settle an interrupted update, waiting a bounded time for other holders.
    pub(super) fn own_within(binary: &Path, limit: Duration) -> Result<Arc<Self>, DaemonError> {
        let fence = Self::for_binary(binary)?;
        let mut wait = Backoff::new(limit);
        while !fence.try_own()? {
            if !wait.pause() {
                return Err(DaemonError::Invalid(format!(
                    "The Akort installation in {} is in use by another Akort daemon, so its interrupted update cannot be finished. Stop that daemon, then start this one again.",
                    fence.dir.display()
                )));
            }
        }
        Ok(fence)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether this process holds the in-use lock, shared or exclusively.
    pub fn holds_in_use(&self) -> bool {
        self.held.lock().in_use.is_some()
    }

    /// Whether this process may change the installed binaries.
    pub fn holds_exclusive(&self) -> bool {
        let held = self.held.lock();
        held.update.is_some() && held.in_use.is_some() && held.exclusive
    }

    /// Update step 1: takes the update lock, then swaps the shared in-use lock for the exclusive one.
    ///
    /// A refusal leaves the locks as [`Self::hand_back`] does.
    pub fn begin_update(&self) -> Result<(), DaemonError> {
        let refuse_unwritable = |error: DaemonError| match is_unwritable(&error) {
            true => cannot_update_here(&self.dir),
            false => error,
        };
        let mut held = self.held.lock();
        let update = match held.update {
            Some(_) => None,
            None => HeldFileLock::try_exclusive(
                self.open(INSTALL_UPDATE_LOCK_FILE)
                    .map_err(refuse_unwritable)?,
            )?
            .ok(),
        };
        let Some(update) = update else {
            return Err(DaemonError::Invalid(format!(
                "Another update of the Akort installation in {} is running.",
                self.dir.display()
            )));
        };
        let in_use = self
            .open(INSTALL_IN_USE_LOCK_FILE)
            .map_err(refuse_unwritable)?;
        held.update = Some(update);
        held.in_use = None;
        let refused = match HeldFileLock::try_exclusive(in_use) {
            Ok(Ok(lock)) => {
                held.in_use = Some(lock);
                held.exclusive = true;
                return Ok(());
            }
            Ok(Err(_)) => DaemonError::Invalid(format!(
                "Another Akort daemon is running from {}. Stop it, then update.",
                self.dir.display()
            )),
            Err(error) => error.into(),
        };
        self.hand_back_held(&mut held);
        Err(refused)
    }

    /// Ends an update that failed before its drain: back to the shared in-use lock, then the update lock is free.
    ///
    /// If the shared lock cannot be taken back, the update lock stays held until this process exits.
    pub fn hand_back(&self) {
        self.hand_back_held(&mut self.held.lock());
    }

    fn hand_back_held(&self, held: &mut Held) {
        held.in_use = None;
        held.exclusive = false;
        let shared = self
            .open(INSTALL_IN_USE_LOCK_FILE)
            .and_then(|file| Ok(HeldFileLock::try_shared(file)?));
        let reason = match shared {
            Ok(Ok(lock)) => {
                held.in_use = Some(lock);
                held.update = None;
                return;
            }
            Ok(Err(_)) => "another process holds it exclusively".to_owned(),
            Err(error) => error.to_string(),
        };
        tracing::error!(
            code = "install_fence_degraded",
            dir = %self.dir.display(),
            reason,
            "could not take the in-use lock back; updates in this folder stay blocked until this akortd exits"
        );
        if let Some(update) = held.update.take() {
            std::mem::forget(update);
        }
    }

    /// Frees both locks, as the end of this process would.
    pub(super) fn release(&self) {
        *self.held.lock() = Held::default();
    }

    fn try_share(&self) -> Result<bool, DaemonError> {
        let Ok(lock) = HeldFileLock::try_shared(self.open(INSTALL_IN_USE_LOCK_FILE)?)? else {
            return Ok(false);
        };
        *self.held.lock() = Held {
            update: None,
            in_use: Some(lock),
            exclusive: false,
        };
        Ok(true)
    }

    /// Takes both locks exclusively, or neither.
    fn try_own(&self) -> Result<bool, DaemonError> {
        let Ok(update) = HeldFileLock::try_exclusive(self.open(INSTALL_UPDATE_LOCK_FILE)?)? else {
            return Ok(false);
        };
        let Ok(in_use) = HeldFileLock::try_exclusive(self.open(INSTALL_IN_USE_LOCK_FILE)?)? else {
            return Ok(false);
        };
        *self.held.lock() = Held {
            update: Some(update),
            in_use: Some(in_use),
            exclusive: true,
        };
        Ok(true)
    }

    /// Opens a lock file without `ipc::open_private_lock_file`, which would make the whole install folder private.
    fn open(&self, name: &str) -> Result<std::fs::File, DaemonError> {
        let path = self.dir.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let file = options.open(&path)?;
        if !file.metadata()?.is_file() {
            return Err(DaemonError::Invalid(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        Ok(file)
    }
}
