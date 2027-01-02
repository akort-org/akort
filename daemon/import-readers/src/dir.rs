// SPDX-License-Identifier: AGPL-3.0-only

//! Folders and files of a source: no link below the root is followed, and no file that holds a login is opened.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::{Component, Path, PathBuf, Prefix};

use akort_import_format::Millis;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    /// A symlink, or any reparse point on Windows; it is listed but never followed.
    Link,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    pub size: u64,
    pub modified: Option<Millis>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub meta: Meta,
}

/// A volume and a file on it.
pub type FileId = [i128; 2];

/// Which file a name leads to and in which folder, with its size and its time as the file system keeps them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub folder: FileId,
    pub file: FileId,
    pub size: u64,
    pub modified: i128,
}

/// What a folder holds, by name, and what could not be told about it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// Entries whose name is no Unicode or that could not be looked at.
    pub unreadable: u32,
    /// Entries left out because their name says that they hold a login.
    pub protected: u32,
    /// The budget ran out before the end of the folder.
    pub is_cut: bool,
}

/// An open folder. What is opened through it stays below it, also if somebody swaps a folder for a link meanwhile.
pub struct Dir {
    handle: platform::Handle,
    real_path: PathBuf,
}

impl Dir {
    /// Opens the root of a source. The owner may have put it behind a link, so only here links are followed; the open folder itself then says where it is.
    pub fn open(root: &Path) -> io::Result<Self> {
        check_root(root)?;
        let handle = platform::Handle::open(root)?;
        let real_path = check_place(handle.real_path())?;
        Ok(Self { handle, real_path })
    }

    /// Where the folder was when it was opened, without links.
    pub fn real_path(&self) -> &Path {
        &self.real_path
    }

    /// Each entry takes one from `budget`. Entries that hold a login are left out. Two listings of one `Dir` must not run at the same time: on Windows they share their position.
    pub fn entries(&self, budget: &mut usize) -> io::Result<Listing> {
        let mut names = self.handle.names(budget.saturating_add(1))?;
        let mut listing = Listing {
            is_cut: names.len() > *budget,
            ..Listing::default()
        };
        names.truncate(*budget);
        *budget -= names.len();
        for name in names {
            let Some(name) = name else {
                listing.unreadable += 1;
                continue;
            };
            if holds_login(&name) {
                listing.protected += 1;
                continue;
            }
            match self.handle.meta(&name) {
                Ok(meta) => listing.entries.push(Entry { name, meta }),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => listing.unreadable += 1,
            }
        }
        listing.entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(listing)
    }

    /// `None` if there is nothing of that name.
    pub fn meta(&self, name: &str) -> io::Result<Option<Meta>> {
        check(name)?;
        match self.handle.meta(name) {
            Ok(meta) => Ok(Some(meta)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Looks at a regular file by its name; `None` if there is none. On Unix it is not opened, because closing it would drop every lock this process has on it, also those of SQLite.
    pub fn stamp(&self, name: &str) -> io::Result<Option<Stamp>> {
        check(name)?;
        match self.handle.stamp(name) {
            Ok(stamp) => Ok(Some(stamp)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn child(&self, name: &str) -> io::Result<Self> {
        check(name)?;
        Ok(Self {
            handle: self.handle.child(name)?,
            real_path: self.real_path.join(name),
        })
    }

    /// Opens a regular file by its path below this folder, with `/` between the parts.
    pub fn file(&self, path: &str) -> io::Result<File> {
        let Some((folders, name)) = path.rsplit_once('/') else {
            check(path)?;
            let file = self.handle.file(path)?;
            #[cfg(test)]
            opened::record();
            return Ok(file);
        };
        let mut parts = folders.split('/');
        let mut dir = self.child(parts.next().unwrap_or_default())?;
        for part in parts {
            dir = dir.child(part)?;
        }
        dir.file(name)
    }
}

/// The whole file, or `None` if it has more than `max` bytes.
pub fn read_at_most(file: File, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    file.take((max as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() <= max).then_some(bytes))
}

fn check(name: &str) -> io::Result<()> {
    check_name(name)?;
    if holds_login(name) {
        return Err(refused("a file that holds a login"));
    }
    Ok(())
}

/// A path may come from a client, so each part must be one plain name.
fn check_name(name: &str) -> io::Result<()> {
    // Windows drops dots and spaces at the end, and `:` leads to a drive or to a hidden stream of a file.
    let is_other_name_on_windows =
        cfg!(windows) && (name.contains(['\\', ':']) || name.ends_with(['.', ' ']));
    if matches!(name, "" | "." | "..") || name.contains('/') || is_other_name_on_windows {
        return Err(refused("not a plain name"));
    }
    Ok(())
}

/// Accepts a root only if each part of its path is known, could be read and holds no login.
fn check_root(root: &Path) -> io::Result<()> {
    root.components().try_for_each(|part| match part {
        Component::Prefix(prefix) => check_prefix(prefix.kind()),
        Component::Normal(name) => check_folder(name),
        Component::RootDir | Component::CurDir | Component::ParentDir => Ok(()),
    })
}

/// The start of a Windows path: a drive, or a share, which is checked like a folder.
pub(crate) fn check_prefix(prefix: Prefix<'_>) -> io::Result<()> {
    match prefix {
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) => Ok(()),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            check_folder(server).and_then(|()| check_folder(share))
        }
        _ => Err(refused("a kind of path that is not known")),
    }
}

fn check_folder(name: &OsStr) -> io::Result<()> {
    match name.to_str() {
        None => Err(refused("a folder whose name is no valid text")),
        Some(name) if holds_login(name) => Err(refused("a folder that holds a login")),
        Some(_) => Ok(()),
    }
}

/// The place an open root gave for itself. Without one the root is refused, whatever the error was, so it never counts as missing.
pub(crate) fn check_place(place: io::Result<PathBuf>) -> io::Result<PathBuf> {
    let place = place.ok().filter(|place| place.is_absolute());
    let place = place.ok_or_else(|| refused("a folder that does not say where it is"))?;
    check_root(&place)?;
    Ok(place)
}

/// Why this module refused something, in fixed words; only they may be shown.
#[derive(Debug)]
struct Refusal(&'static str);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refusal {}

fn refused(why: &'static str) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, Refusal(why))
}

/// The fixed words for an error of this module, also for one of the system.
pub fn reason(error: &io::Error) -> &'static str {
    let refusal = error.get_ref().and_then(|inner| inner.downcast_ref());
    refusal.map_or("a folder that cannot be read", |refusal: &Refusal| {
        refusal.0
    })
}

/// `secrets`, `.credentials.json`, `auth.json`, `.env`, `.env.*`, `*.key` and `*.pem`, in any case.
fn holds_login(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "secrets" | ".credentials.json" | "auth.json" | ".env"
    ) || [".key", ".pem"].iter().any(|end| lower.ends_with(end))
        || lower.starts_with(".env.")
}

/// Reads the buffer that Windows fills with the entries of a folder (`FILE_FULL_DIR_INFO`); apart from the calls, so it is tested everywhere.
#[cfg(any(windows, test))]
pub(crate) mod listing {
    use std::io::{self, ErrorKind};

    /// Where the parts of an entry begin.
    pub(crate) const NEXT: usize = 0;
    pub(crate) const NAME_LEN: usize = 60;
    pub(crate) const NAME: usize = 68;

    /// The names but `.` and `..`, `None` for one that is no UTF-16; an error if a size or an offset does not fit.
    pub(crate) fn names(buffer: &[u8]) -> io::Result<Vec<Option<String>>> {
        let broken = || io::Error::new(ErrorKind::InvalidData, "a broken folder listing");
        let mut names = Vec::new();
        let mut rest = buffer;
        loop {
            let next = number(rest, NEXT).ok_or_else(broken)?;
            let len = number(rest, NAME_LEN).ok_or_else(broken)?;
            if next % 8 != 0 {
                return Err(broken());
            }
            // The last entry has no next one; any other must end before the next begins.
            let end = if next == 0 { rest.len() } else { next };
            let name = rest
                .get(NAME..end)
                .and_then(|name| name.get(..len))
                .filter(|name| !name.is_empty() && name.len() % 2 == 0)
                .ok_or_else(broken)?;
            let units: Vec<u16> = name
                .as_chunks()
                .0
                .iter()
                .map(|unit| u16::from_le_bytes(*unit))
                .collect();
            let name = String::from_utf16(&units).ok();
            if !matches!(name.as_deref(), Some("." | "..")) {
                names.push(name);
            }
            if next == 0 {
                return Ok(names);
            }
            rest = &rest[next..];
        }
    }

    fn number(entry: &[u8], at: usize) -> Option<usize> {
        let bytes = entry.get(at..)?.first_chunk()?;
        usize::try_from(u32::from_le_bytes(*bytes)).ok()
    }
}

/// How many files this thread opened through a [`Dir`].
#[cfg(test)]
pub(crate) mod opened {
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record() {
        COUNT.set(COUNT.get() + 1);
    }

    /// Since the last call.
    pub(crate) fn take() -> usize {
        COUNT.take()
    }
}

#[cfg(unix)]
mod platform {
    #[cfg(target_vendor = "apple")]
    use std::ffi::OsString;
    use std::fs::File;
    use std::io;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    use std::os::fd::AsRawFd;
    use std::os::fd::OwnedFd;
    #[cfg(target_vendor = "apple")]
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, Stat};

    use super::{FileId, Kind, Meta, Stamp, refused};
    use crate::time;

    pub(super) struct Handle(OwnedFd);

    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::CLOEXEC);
    /// Without `NONBLOCK`, opening a pipe would wait for its other end.
    const FILE: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::CLOEXEC);

    impl Handle {
        pub(super) fn open(root: &Path) -> io::Result<Self> {
            Ok(Self(rustix::fs::openat(CWD, root, DIR, Mode::empty())?))
        }

        /// Fails for a folder that was removed: it has no name any more, and Linux would only write that behind the old one.
        pub(super) fn real_path(&self) -> io::Result<PathBuf> {
            let path = self.path()?;
            if rustix::fs::fstat(&self.0)?.st_nlink == 0 {
                return Err(refused("a folder that was removed"));
            }
            Ok(path)
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        fn path(&self) -> io::Result<PathBuf> {
            std::fs::read_link(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
        }

        #[cfg(target_vendor = "apple")]
        fn path(&self) -> io::Result<PathBuf> {
            let path = rustix::fs::getpath(&self.0)?;
            Ok(OsString::from_vec(path.into_bytes()).into())
        }

        /// At most `limit` names, `None` for one that is no UTF-8.
        pub(super) fn names(&self, limit: usize) -> io::Result<Vec<Option<String>>> {
            let mut names = Vec::new();
            for entry in rustix::fs::Dir::read_from(&self.0)? {
                if names.len() >= limit {
                    break;
                }
                let entry = entry?;
                let name = entry.file_name();
                if name != c"." && name != c".." {
                    names.push(name.to_str().ok().map(str::to_owned));
                }
            }
            Ok(names)
        }

        pub(super) fn meta(&self, name: &str) -> io::Result<Meta> {
            let stat = rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let since = u64::try_from(stat.st_mtime)
                .ok()
                .map(|seconds| Duration::new(seconds, stat.st_mtime_nsec as u32));
            Ok(Meta {
                kind: match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Directory => Kind::Dir,
                    FileType::RegularFile => Kind::File,
                    FileType::Symlink => Kind::Link,
                    _ => Kind::Other,
                },
                size: u64::try_from(stat.st_size).unwrap_or(0),
                modified: since
                    .and_then(|since| UNIX_EPOCH.checked_add(since))
                    .and_then(time::of_file),
            })
        }

        pub(super) fn stamp(&self, name: &str) -> io::Result<Stamp> {
            let id = |stat: &Stat| -> FileId { [stat.st_dev.into(), stat.st_ino.into()] };
            let stat = rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(refused("not a regular file"));
            }
            let (seconds, nanos) = (i128::from(stat.st_mtime), i128::from(stat.st_mtime_nsec));
            Ok(Stamp {
                folder: id(&rustix::fs::fstat(&self.0)?),
                file: id(&stat),
                size: u64::try_from(stat.st_size).unwrap_or(0),
                modified: seconds * 1_000_000_000 + nanos,
            })
        }

        pub(super) fn child(&self, name: &str) -> io::Result<Self> {
            let flags = DIR.union(OFlags::NOFOLLOW);
            Ok(Self(rustix::fs::openat(
                &self.0,
                name,
                flags,
                Mode::empty(),
            )?))
        }

        pub(super) fn file(&self, name: &str) -> io::Result<File> {
            let file = File::from(rustix::fs::openat(&self.0, name, FILE, Mode::empty())?);
            if !file.metadata()?.is_file() {
                return Err(refused("not a regular file"));
            }
            Ok(file)
        }
    }
}
