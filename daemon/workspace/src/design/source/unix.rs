// SPDX-License-Identifier: AGPL-3.0-only
//! Descriptor walk: every component is opened relative to its parent with `O_NOFOLLOW`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, fstat, openat, statat};
use rustix::io::Errno;

use super::{EntryKind, SourceError, Step};

// Linux O_PATH works on search-only (0111) folders; O_DIRECTORY|O_NOFOLLOW still rejects symlinks.
#[cfg(target_os = "linux")]
const FOLDER: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);
#[cfg(not(target_os = "linux"))]
const FOLDER: OFlags = LISTABLE;
const LISTABLE: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const LEAF: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// The folder a file was opened in; `None` is the root, which outlives the read anyway.
pub(super) type Pins = Option<OwnedFd>;

pub(super) struct Root(OwnedFd);

impl Root {
    pub(super) fn open(root: &Path, step: &dyn Fn(Step)) -> Result<Self, SourceError> {
        let dir = walk_to_root(root)?;
        step(Step::RootOpened);
        verify_root(&dir, root)?;
        Ok(Self(dir))
    }

    pub(super) fn open_file(
        &self,
        segments: &[&str],
        step: &dyn Fn(Step),
    ) -> Result<(File, Pins), SourceError> {
        let (name, folder) = self.open_parent(segments, step)?;
        let fd = openat(self.at(folder.as_ref()), name, LEAF, Mode::empty()).map_err(errno)?;
        let file = File::from(fd);
        let meta = file.metadata().map_err(|e| SourceError::other_io(&e))?;
        if !meta.is_file() {
            return Err(SourceError::NotFile);
        }
        Ok((file, folder))
    }

    /// `None` when nothing is there; a link or special file is an error.
    pub(super) fn probe(
        &self,
        segments: &[&str],
        step: &dyn Fn(Step),
    ) -> Result<Option<EntryKind>, SourceError> {
        match self.open_parent(segments, step) {
            Ok((name, folder)) => kind_of(self.at(folder.as_ref()), OsStr::new(name)),
            Err(SourceError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn entries(
        &self,
        segments: &[&str],
        step: &dyn Fn(Step),
    ) -> Result<Entries, SourceError> {
        let folder = self.walk(segments, step)?;
        // An O_PATH descriptor cannot be read, so the same folder is opened again through itself.
        let folder =
            openat(self.at(folder.as_ref()), ".", LISTABLE, Mode::empty()).map_err(errno)?;
        let stream = Dir::read_from(&folder).map_err(errno)?;
        Ok(Entries { folder, stream })
    }

    fn at<'a>(&'a self, folder: Option<&'a OwnedFd>) -> BorrowedFd<'a> {
        folder.unwrap_or(&self.0).as_fd()
    }

    fn open_parent<'a>(
        &self,
        segments: &[&'a str],
        step: &dyn Fn(Step),
    ) -> Result<(&'a str, Option<OwnedFd>), SourceError> {
        let (name, parents) = segments.split_last().ok_or(SourceError::Empty)?;
        let folder = self.walk(parents, step).map_err(SourceError::on_the_way)?;
        Ok((*name, folder))
    }

    fn walk(&self, segments: &[&str], step: &dyn Fn(Step)) -> Result<Option<OwnedFd>, SourceError> {
        let mut folder: Option<OwnedFd> = None;
        for (index, segment) in segments.iter().enumerate() {
            folder = Some(open_folder(self.at(folder.as_ref()), OsStr::new(segment))?);
            step(Step::Folder(index + 1));
        }
        Ok(folder)
    }
}

pub(super) struct Entries {
    folder: OwnedFd,
    stream: Dir,
}

impl Entries {
    pub(super) fn next(&mut self, step: &dyn Fn(Step)) -> Result<Option<OsString>, SourceError> {
        for entry in self.stream.by_ref() {
            let entry = entry.map_err(errno)?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                step(Step::Name);
                return Ok(Some(OsStr::from_bytes(name).to_owned()));
            }
        }
        Ok(None)
    }

    pub(super) fn kind(&self, name: &OsStr) -> Result<Option<EntryKind>, SourceError> {
        kind_of(self.folder.as_fd(), name)
    }
}

fn errno(error: Errno) -> SourceError {
    match error {
        Errno::NOENT => SourceError::NotFound,
        Errno::LOOP => SourceError::Symlink,
        other => SourceError::other_io(&other.into()),
    }
}

fn kind_of(folder: BorrowedFd<'_>, name: &OsStr) -> Result<Option<EntryKind>, SourceError> {
    let stat = match statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(errno(error)),
    };
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => Ok(Some(EntryKind::File)),
        FileType::Directory => Ok(Some(EntryKind::Dir)),
        FileType::Symlink => Err(SourceError::Symlink),
        _ => Err(SourceError::Special),
    }
}

fn open_folder(parent: BorrowedFd<'_>, name: &OsStr) -> Result<OwnedFd, SourceError> {
    match openat(parent, name, FOLDER | OFlags::NOFOLLOW, Mode::empty()) {
        // O_DIRECTORY|O_NOFOLLOW yields NOTDIR for symlinks too, so classify by lstat.
        Err(Errno::NOTDIR) => match kind_of(parent, name) {
            Err(SourceError::Symlink) => Err(SourceError::Symlink),
            _ => Err(SourceError::NotDirectory),
        },
        opened => opened.map_err(errno),
    }
}

/// Walks from `/` or `.` one component at a time, so neither a symlinked root nor ancestor is traversed.
fn walk_to_root(root: &Path) -> Result<OwnedFd, SourceError> {
    if root.as_os_str().is_empty() {
        return Err(SourceError::Empty);
    }
    let base = if root.is_absolute() { "/" } else { "." };
    let mut dir = openat(CWD, base, FOLDER, Mode::empty()).map_err(errno)?;
    for component in root.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => return Err(SourceError::Traversal),
            Component::Normal(name) => dir = open_folder(dir.as_fd(), name)?,
            Component::Prefix(_) => return Err(SourceError::Unsupported),
        }
    }
    Ok(dir)
}

/// A second walk must end at the held folder; holding it keeps its inode number from being reused.
fn verify_root(held: &OwnedFd, root: &Path) -> Result<(), SourceError> {
    let again = walk_to_root(root).map_err(|error| match error {
        SourceError::Symlink | SourceError::NotFound | SourceError::NotDirectory => {
            SourceError::RootChanged
        }
        other => other,
    })?;
    let held = fstat(held).map_err(errno)?;
    let again = fstat(&again).map_err(errno)?;
    if (held.st_dev, held.st_ino) != (again.st_dev, again.st_ino) {
        return Err(SourceError::RootChanged);
    }
    Ok(())
}
