// SPDX-License-Identifier: AGPL-3.0-only
//! The open folder `$STATE_DIR/artifacts/sha256`; every file operation of a writer goes through its handle.

#[cfg(any(unix, windows))]
use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(windows)]
use super::win_fs;

#[cfg(any(unix, windows))]
const SEGMENTS: [&str; 2] = ["artifacts", "sha256"];

/// Links in the path to the folder are refused when it is opened, and the handle keeps pointing at that folder.
#[derive(Debug)]
pub(super) struct StoreDir {
    #[cfg(unix)]
    dir: File,
    #[cfg(windows)]
    held_dirs: Vec<File>,
    #[cfg(windows)]
    root_index: usize,
    #[cfg(windows)]
    path: std::path::PathBuf,
    #[cfg(not(any(unix, windows)))]
    never: std::convert::Infallible,
}

/// Creates what is missing and syncs every folder, old ones too: their creator may not have synced them yet.
pub(super) fn open_store_dir(state_dir: &Path) -> io::Result<StoreDir> {
    StoreDir::open(state_dir, true)
}

/// `None` when nothing was ever stored.
pub(super) fn open_existing_store_dir(state_dir: &Path) -> io::Result<Option<StoreDir>> {
    match StoreDir::open(state_dir, false) {
        Ok(store) => Ok(Some(store)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl StoreDir {
    /// Deletes a file nobody needs any more; one that stays is logged and left to the next start.
    pub(super) fn discard(&self, name: &str) {
        if let Err(error) = self.remove(name) {
            tracing::warn!(
                code = "artifact_file_not_deleted",
                name,
                %error,
                "could not delete a file of the artifact store; the next start does"
            );
        }
    }
}

#[cfg(unix)]
impl StoreDir {
    fn open(state_dir: &Path, create: bool) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags, mkdirat, openat};
        use rustix::io::Errno;

        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = File::from(super::open_root_nofollow_from(rustix::fs::CWD, state_dir)?);
        let mut folder = "state";
        for segment in SEGMENTS {
            if create {
                match mkdirat(&dir, segment, Mode::from_raw_mode(0o700)) {
                    Ok(()) => record(|| format!("create {segment}")),
                    Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                sync_folder(&dir, folder)?;
            }
            let child = openat(&dir, segment, flags, Mode::empty()).map_err(|err| match err {
                Errno::LOOP | Errno::NOTDIR => io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "artifact store symlink or non-directory refused",
                ),
                other => other.into(),
            })?;
            dir = File::from(child);
            folder = segment;
        }
        if create {
            sync_folder(&dir, folder)?;
        }
        Ok(Self { dir })
    }

    /// Writes and syncs a file that must not exist yet; one it could not finish is deleted.
    pub(super) fn write_new(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;

        use rustix::fs::{Mode, OFlags, openat};

        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(openat(&self.dir, name, flags, Mode::from_raw_mode(0o600))?);
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        match &written {
            Ok(()) => record(|| format!("write and sync {name}")),
            Err(_) => self.discard(name),
        }
        written
    }

    pub(super) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        rustix::fs::renameat(&self.dir, from, &self.dir, to)?;
        record(|| format!("rename {from} to {to}"));
        Ok(())
    }

    /// Makes created, renamed and deleted names survive a power cut.
    pub(super) fn sync(&self) -> io::Result<()> {
        sync_folder(&self.dir, "sha256")
    }

    /// Whether there was such a file.
    pub(super) fn remove(&self, name: &str) -> io::Result<bool> {
        match rustix::fs::unlinkat(&self.dir, name, rustix::fs::AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn is_folder(&self, name: &str) -> io::Result<bool> {
        use rustix::fs::{AtFlags, FileType, statat};

        match statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode) == FileType::Directory),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Every name that is UTF-8, as all names of the store are.
    pub(super) fn names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in rustix::fs::Dir::read_from(&self.dir)? {
            if let Ok(name) = entry?.file_name().to_str() {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }
}

/// `File::sync_all`, because on macOS a plain `fsync` leaves the data in the drive's cache.
#[cfg(unix)]
fn sync_folder(dir: &File, folder: &str) -> io::Result<()> {
    dir.sync_all()?;
    record(|| format!("sync {folder}"));
    Ok(())
}

#[cfg(windows)]
impl StoreDir {
    fn open(state_dir: &Path, create: bool) -> io::Result<Self> {
        let (mut path, mut held_dirs) = win_fs::open_root_chain(state_dir)?;
        let root_index = held_dirs.len() - 1;
        for segment in SEGMENTS {
            path = if create {
                win_fs::ensure_pinned_child_dir(&mut held_dirs, root_index, &path, segment)?
            } else {
                let child = win_fs::verbatim_child(&path, segment.as_ref());
                let dir = win_fs::open_pinned_dir(&child)?;
                win_fs::verify_contained(&held_dirs, root_index, &dir)?;
                held_dirs.push(dir);
                child
            };
        }
        Ok(Self {
            held_dirs,
            root_index,
            path,
        })
    }

    /// Writes and syncs a file that must not exist yet; one it could not finish is deleted.
    pub(super) fn write_new(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        win_fs::write_new_in_pinned_dir(&self.held_dirs, self.root_index, &self.path, name, bytes)?;
        record(|| format!("write and sync {name}"));
        Ok(())
    }

    pub(super) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        win_fs::rename_in_pinned_dir(&self.held_dirs, self.root_index, &self.path, from, to)?;
        record(|| format!("rename {from} to {to}"));
        Ok(())
    }

    /// Nothing to do: NTFS logs folder changes itself, and the rename is `MOVEFILE_WRITE_THROUGH`.
    pub(super) fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    /// Whether there was such a file.
    pub(super) fn remove(&self, name: &str) -> io::Result<bool> {
        win_fs::validate_single_segment(name)?;
        match std::fs::remove_file(win_fs::verbatim_child(&self.path, name.as_ref())) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn is_folder(&self, name: &str) -> io::Result<bool> {
        win_fs::validate_single_segment(name)?;
        match std::fs::symlink_metadata(win_fs::verbatim_child(&self.path, name.as_ref())) {
            Ok(meta) => Ok(meta.is_dir()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Every name that is Unicode, as all names of the store are.
    pub(super) fn names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.path)? {
            if let Ok(name) = entry?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }
}

#[cfg(not(any(unix, windows)))]
impl StoreDir {
    fn open(_state_dir: &Path, _create: bool) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "disk-backed artifact writes require OS handle containment on this platform",
        ))
    }

    pub(super) fn write_new(&self, _name: &str, _bytes: &[u8]) -> io::Result<()> {
        match self.never {}
    }

    pub(super) fn rename(&self, _from: &str, _to: &str) -> io::Result<()> {
        match self.never {}
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        match self.never {}
    }

    pub(super) fn remove(&self, _name: &str) -> io::Result<bool> {
        match self.never {}
    }

    pub(super) fn is_folder(&self, _name: &str) -> io::Result<bool> {
        match self.never {}
    }

    pub(super) fn names(&self) -> io::Result<Vec<String>> {
        match self.never {}
    }
}

/// Tells a test which file operation succeeded; other builds never format it.
#[cfg(any(unix, windows))]
#[inline]
fn record(_operation: impl FnOnce() -> String) {
    #[cfg(test)]
    recorder::push(_operation());
}

/// The file operations of this thread, in order.
#[cfg(test)]
pub(super) mod recorder {
    use std::cell::RefCell;

    thread_local! {
        static OPERATIONS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    #[cfg(any(unix, windows))]
    pub(super) fn push(operation: String) {
        OPERATIONS.with_borrow_mut(|operations| operations.push(operation));
    }

    #[cfg(unix)]
    pub(in crate::artifacts) fn take() -> Vec<String> {
        OPERATIONS.take()
    }
}
