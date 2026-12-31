//! Where hosts keep their files, and the only way to them: an exact path below the state dir, never through a link.

use std::collections::BTreeMap;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::sync::{Arc, Weak};

use akort_daemon_routing::routing::login_store::{FolderRule, open_dir_below};
use akort_providers::pool::PoolError;
use parking_lot::Mutex;

const URI_SCHEME: &str = "acp-fifo://";
pub(crate) const HOSTS_DIR: &str = "acp-hosts";
pub(crate) const HOST_FILE: &str = "host.json";
pub(crate) const BINDINGS_FILE: &str = "bindings.json";

/// `<state>/acp-hosts/<name>`, which holds one kind of host.
#[derive(Debug, Clone)]
pub(crate) struct HostRoot {
    state_dir: PathBuf,
    name: String,
}

/// The folder of one host: `<root>/<slot>/<instance>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostFolder {
    pub(crate) slot: String,
    pub(crate) path: PathBuf,
}

impl HostRoot {
    /// Hosts that run on whatever login the agent finds.
    pub(crate) fn open(state_dir: &Path, adapter_key: &str) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            name: adapter_key.to_owned(),
        }
    }

    /// Hosts kept from the keyring; nothing that was started any other way has ever been put here.
    pub(crate) fn sealed(state_dir: &Path, adapter_key: &str) -> Self {
        Self::open(state_dir, &format!("{adapter_key}-sealed"))
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.state_dir.join(HOSTS_DIR).join(&self.name)
    }

    pub(crate) fn folder(&self, slot: &str, instance: &str) -> HostFolder {
        HostFolder {
            slot: slot.to_owned(),
            path: self.path().join(slot).join(instance),
        }
    }

    /// Makes the folder of a new host, unless something on the way leads elsewhere.
    pub(crate) fn create(&self, folder: &HostFolder) -> Result<(), PoolError> {
        let make = |dir: &Path| {
            std::fs::create_dir_all(dir).map_err(|error| {
                PoolError::Launch(format!("acp: create host dir {}: {error}", dir.display()))
            })
        };
        make(&self.state_dir)?;
        // What exists is checked first, so nothing is ever made behind a link.
        self.walk(folder)?;
        make(&folder.path)?;
        self.check(folder)
    }

    /// Compares text, because path components would hide a trailing slash and `.`.
    pub(crate) fn parse(&self, uri: &str) -> Option<HostFolder> {
        let root = uri_of(&self.path());
        let below = uri.strip_prefix(&root)?.strip_prefix(MAIN_SEPARATOR)?;
        let (slot, instance) = below.split_once(MAIN_SEPARATOR)?;
        [slot, instance]
            .iter()
            .all(|name| {
                !matches!(*name, "" | "." | "..") && !name.contains(['/', MAIN_SEPARATOR, '\0'])
            })
            .then(|| self.folder(slot, instance))
    }

    /// Refuses a host folder that is missing, reached through a link or owned by another user.
    pub(crate) fn check(&self, folder: &HostFolder) -> Result<(), PoolError> {
        match self.walk(folder)? {
            true => Ok(()),
            false => Err(refused(folder, "does not exist")),
        }
    }

    /// Whether the whole way exists; every part that does must be the user's own folder and no link.
    fn walk(&self, folder: &HostFolder) -> Result<bool, PoolError> {
        let below = folder
            .path
            .strip_prefix(&self.state_dir)
            .map_err(|error| refused(folder, error))?;
        let below: Vec<_> = below.components().collect();
        let rule = FolderRule::OwnedByUser;
        open_dir_below(&self.state_dir, &below, current_uid(), rule)
            .map(|found| found.is_some())
            .map_err(|error| refused(folder, error))
    }
}

fn refused(folder: &HostFolder, problem: impl std::fmt::Display) -> PoolError {
    PoolError::Launch(format!(
        "acp: host folder {}: {problem}",
        folder.path.display()
    ))
}

pub(crate) fn uri_of(dir: &Path) -> String {
    format!("{URI_SCHEME}{}", dir.display())
}

pub(crate) fn current_uid() -> u32 {
    #[cfg(unix)]
    return rustix::process::geteuid().as_raw();
    #[cfg(not(unix))]
    0
}

/// Bounds what a swapped-in file can make akortd hold; at about 400 bytes a binding no host gets near it.
#[cfg(unix)]
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// The host folder holding `path`, pinned so it cannot be a link, and the name in it.
#[cfg(unix)]
fn pinned_parent(path: &Path) -> std::io::Result<(std::os::fd::OwnedFd, &str)> {
    use rustix::fs::{Mode, OFlags};

    let name = path.file_name().and_then(|name| name.to_str());
    let (Some(dir), Some(name)) = (path.parent(), name) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok((rustix::fs::open(dir, flags, Mode::empty())?, name))
}

/// Reads one of a host's own files; a link or anything but a regular file is an error.
#[cfg(unix)]
pub(crate) fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::os::fd::AsFd;

    let (dir, name) = pinned_parent(path)?;
    akort_providers::private_dir::read_private_file_at(dir.as_fd(), name, MAX_FILE_BYTES)
        .map_err(std::io::Error::other)?
        .ok_or_else(|| std::io::ErrorKind::NotFound.into())
}

/// Replaces `path` through an exclusive temp file of its own, then syncs the folder.
#[cfg(unix)]
pub(crate) fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::fd::AsFd;

    let (dir, name) = pinned_parent(path)?;
    akort_providers::private_dir::write_private_file_at(dir.as_fd(), name, bytes)
        .map_err(std::io::Error::other)
}

/// Hosts need FIFOs, so there is none to read here.
#[cfg(not(unix))]
pub(crate) fn read(_path: &Path) -> std::io::Result<Vec<u8>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
pub(crate) fn write_durably(_path: &Path, _bytes: &[u8]) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// One lock per host folder with a live connection.
#[derive(Default)]
pub(crate) struct FolderLocks(Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>>);

/// Every connection of this process takes its folder's lock from here.
pub(crate) static FOLDER_LOCKS: FolderLocks = FolderLocks(Mutex::new(BTreeMap::new()));

impl FolderLocks {
    /// The lock all holders for `dir` share; entries nobody holds any more are dropped here.
    pub(crate) fn of(&self, dir: &Path) -> Arc<Mutex<()>> {
        let mut locks = self.0.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(dir).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::default();
        locks.insert(dir.to_path_buf(), Arc::downgrade(&lock));
        lock
    }
}

#[cfg(all(test, unix))]
#[path = "host_files_tests.rs"]
mod tests;
