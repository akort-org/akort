// SPDX-License-Identifier: AGPL-3.0-only

//! Platform-pinned directory handles and bounded metadata I/O for git worktree inspection.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use super::WorktreeIoError;
use crate::discovery::normalize_workspace_key;

pub(super) enum OpenErr {
    NotFound,
    Io(WorktreeIoError),
}

pub(super) enum DotGitKind {
    Missing,
    Directory,
    RegularFile,
}

pub(super) enum StartDir {
    Dir(DirHandle),
    Missing,
    NotDir,
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        super::fs_win::is_windows_reparse(meta)
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub(super) fn opt_open<T>(res: Result<T, OpenErr>) -> Result<Option<T>, WorktreeIoError> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(OpenErr::NotFound) => Ok(None),
        Err(OpenErr::Io(e)) => Err(e),
    }
}

fn lstat_opt(path: &Path) -> Result<Option<fs::Metadata>, WorktreeIoError> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(_) => Err(WorktreeIoError::Io),
    }
}

pub(super) fn read_bounded_utf8(
    file: File,
    hint_len: usize,
    max_bytes: usize,
) -> Result<String, WorktreeIoError> {
    let mut buf = Vec::with_capacity(hint_len.min(max_bytes));
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| WorktreeIoError::Io)?;
    if buf.len() > max_bytes {
        Err(WorktreeIoError::InvalidMetadata)
    } else {
        String::from_utf8(buf).map_err(|_| WorktreeIoError::InvalidMetadata)
    }
}

pub(super) fn canonical_or_norm(path: &Path) -> String {
    fs::canonicalize(path)
        .ok()
        .and_then(|p| p.to_str().and_then(normalize_workspace_key))
        .or_else(|| path.to_str().and_then(normalize_workspace_key))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

pub(super) fn resolve_real_path(path: &Path) -> Option<String> {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon.to_str().and_then(normalize_workspace_key);
    }
    let mut cur = path;
    let mut missing = Vec::new();
    for _ in 0..super::MAX_ANCESTOR_LEVELS {
        let name = cur.file_name()?;
        let parent = cur.parent().filter(|p| *p != cur)?;
        missing.push(name);
        if let Ok(mut base) = fs::canonicalize(parent) {
            for seg in missing.into_iter().rev() {
                base.push(seg);
            }
            return base.to_str().and_then(normalize_workspace_key);
        }
        cur = parent;
    }
    None
}

pub(super) struct DirHandle {
    #[cfg(unix)]
    fd: OwnedFd,
    #[cfg(windows)]
    pub(super) pinned_dirs: Vec<File>,
    pub(super) real_path: PathBuf,
}

#[cfg(unix)]
impl DirHandle {
    const DIR_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
        .union(rustix::fs::OFlags::DIRECTORY)
        .union(rustix::fs::OFlags::NOFOLLOW)
        .union(rustix::fs::OFlags::NONBLOCK)
        .union(rustix::fs::OFlags::CLOEXEC);

    fn open_target_root(_target: &Path) -> Result<Self, OpenErr> {
        let fd = rustix::fs::openat(
            rustix::fs::CWD,
            "/",
            Self::DIR_FLAGS,
            rustix::fs::Mode::empty(),
        )
        .map_err(|_| OpenErr::Io(WorktreeIoError::Io))?;
        Ok(Self {
            fd,
            real_path: PathBuf::from("/"),
        })
    }

    fn clone_handle(&self) -> Result<Self, OpenErr> {
        Ok(Self {
            fd: self
                .fd
                .try_clone()
                .map_err(|_| OpenErr::Io(WorktreeIoError::Io))?,
            real_path: self.real_path.clone(),
        })
    }

    pub(super) fn open_child_dir(&self, name: &OsStr) -> Result<Self, OpenErr> {
        use rustix::{
            fs::{AtFlags, FileType, Mode, openat, statat},
            io::Errno,
        };
        match openat(&self.fd, name, Self::DIR_FLAGS, Mode::empty()) {
            Ok(fd) => Ok(Self {
                fd,
                real_path: self.real_path.join(name),
            }),
            Err(Errno::NOENT) => Err(OpenErr::NotFound),
            Err(Errno::LOOP) => Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink)),
            Err(Errno::NOTDIR) => match statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                    Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink))
                }
                _ => Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)),
            },
            Err(_) => Err(OpenErr::Io(WorktreeIoError::Io)),
        }
    }

    pub(super) fn stat_dot_git(&self) -> Result<DotGitKind, WorktreeIoError> {
        use rustix::{
            fs::{AtFlags, FileType, statat},
            io::Errno,
        };
        let st = match statat(&self.fd, ".git", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => return Ok(DotGitKind::Missing),
            Err(_) => return Err(WorktreeIoError::Io),
        };
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                self.open_dot_git_dir()?;
                Ok(DotGitKind::Directory)
            }
            FileType::RegularFile => Ok(DotGitKind::RegularFile),
            FileType::Symlink => Err(WorktreeIoError::UnsafeSymlink),
            _ => Err(WorktreeIoError::NotRegularFile),
        }
    }

    pub(super) fn read_regular_file(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<String>, WorktreeIoError> {
        use rustix::{
            fs::{FileType, Mode, OFlags, fstat, openat},
            io::Errno,
        };
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match openat(&self.fd, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(WorktreeIoError::UnsafeSymlink),
            Err(Errno::NXIO) => return Err(WorktreeIoError::NotRegularFile),
            Err(_) => return Err(WorktreeIoError::Io),
        };
        let st = fstat(&fd).map_err(|_| WorktreeIoError::Io)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(WorktreeIoError::NotRegularFile);
        }
        let size = u64::try_from(st.st_size).map_err(|_| WorktreeIoError::InvalidMetadata)?;
        if size > max_bytes as u64 {
            return Err(WorktreeIoError::InvalidMetadata);
        }
        read_bounded_utf8(File::from(fd), size as usize, max_bytes).map(Some)
    }

    pub(super) fn same_dir(&self, other: &Self) -> Result<bool, WorktreeIoError> {
        let sa = rustix::fs::fstat(&self.fd).map_err(|_| WorktreeIoError::Io)?;
        let sb = rustix::fs::fstat(&other.fd).map_err(|_| WorktreeIoError::Io)?;
        Ok(sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino)
    }
}

#[cfg(all(not(unix), not(windows)))]
impl DirHandle {
    fn open_target_root(target: &Path) -> Result<Self, OpenErr> {
        let mut root = PathBuf::new();
        for comp in target.components() {
            match comp {
                Component::Prefix(p) => root.push(p.as_os_str()),
                Component::RootDir => {
                    root.push(Component::RootDir.as_os_str());
                    break;
                }
                _ => break,
            }
        }
        Ok(Self { real_path: root })
    }

    fn clone_handle(&self) -> Result<Self, OpenErr> {
        Ok(Self {
            real_path: self.real_path.clone(),
        })
    }

    pub(super) fn stat_dot_git(&self) -> Result<DotGitKind, WorktreeIoError> {
        let Some(m) = lstat_opt(&self.real_path.join(".git"))? else {
            return Ok(DotGitKind::Missing);
        };
        if m.file_type().is_symlink() {
            Err(WorktreeIoError::UnsafeSymlink)
        } else if m.file_type().is_dir() {
            self.open_dot_git_dir()?;
            Ok(DotGitKind::Directory)
        } else if m.file_type().is_file() {
            Ok(DotGitKind::RegularFile)
        } else {
            Err(WorktreeIoError::NotRegularFile)
        }
    }

    pub(super) fn same_dir(&self, other: &Self) -> Result<bool, WorktreeIoError> {
        Ok(canonical_or_norm(&self.real_path) == canonical_or_norm(&other.real_path))
    }

    pub(super) fn open_child_dir(&self, name: &OsStr) -> Result<Self, OpenErr> {
        let next = self.real_path.join(name);
        let Some(m) = lstat_opt(&next).map_err(OpenErr::Io)? else {
            return Err(OpenErr::NotFound);
        };
        if m.file_type().is_symlink() {
            Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink))
        } else if !m.file_type().is_dir() {
            Err(OpenErr::Io(WorktreeIoError::InvalidMetadata))
        } else {
            Ok(Self { real_path: next })
        }
    }

    pub(super) fn read_regular_file(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<String>, WorktreeIoError> {
        let path = self.real_path.join(name);
        let Some(m) = lstat_opt(&path)? else {
            return Ok(None);
        };
        if m.file_type().is_symlink() {
            return Err(WorktreeIoError::UnsafeSymlink);
        }
        if !m.file_type().is_file() {
            return Err(WorktreeIoError::NotRegularFile);
        }
        if m.len() > max_bytes as u64 {
            return Err(WorktreeIoError::InvalidMetadata);
        }
        let file = File::open(&path).map_err(|_| WorktreeIoError::Io)?;
        if !file
            .metadata()
            .map_err(|_| WorktreeIoError::Io)?
            .file_type()
            .is_file()
        {
            return Err(WorktreeIoError::NotRegularFile);
        }
        read_bounded_utf8(file, m.len() as usize, max_bytes).map(Some)
    }
}

impl DirHandle {
    pub(super) fn open_dot_git_dir(&self) -> Result<(), WorktreeIoError> {
        self.open_child_dir(OsStr::new(".git"))
            .map(|_| ())
            .map_err(|e| match e {
                OpenErr::NotFound => WorktreeIoError::Io,
                OpenErr::Io(err) => err,
            })
    }

    #[cfg(not(windows))]
    fn pop_parent(&self) -> Result<Option<Self>, OpenErr> {
        self.real_path
            .parent()
            .filter(|p| *p != self.real_path)
            .map_or(Ok(None), |p| Self::open_from_root(p).map(Some))
    }

    pub(super) fn open_from_root(path: &Path) -> Result<Self, OpenErr> {
        if !path.is_absolute() {
            return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata));
        }
        let mut dir = Self::open_target_root(path)?;
        for comp in path.components() {
            match comp {
                Component::RootDir => {}
                #[cfg(not(unix))]
                Component::Prefix(_) => {}
                Component::Normal(seg) => dir = dir.open_child_dir(seg)?,
                _ => return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)),
            }
        }
        Ok(dir)
    }

    pub(super) fn open_start(path: &Path) -> Result<StartDir, WorktreeIoError> {
        let Some(meta) = lstat_opt(path)? else {
            return Ok(StartDir::Missing);
        };
        if is_symlink_or_reparse(&meta) {
            return Err(WorktreeIoError::UnsafeSymlink);
        }
        if !meta.file_type().is_dir() {
            return Ok(StartDir::NotDir);
        }
        // Canonicalize the starting path once to resolve legitimate OS prefixes (e.g. macOS /var -> /private/var).
        let real_path = match fs::canonicalize(path) {
            Ok(p) => p,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(StartDir::Missing),
            Err(_) => return Err(WorktreeIoError::Io),
        };
        Ok(opt_open(Self::open_from_root(&real_path))?.map_or(StartDir::Missing, StartDir::Dir))
    }

    pub(super) fn open_relative_dir(&self, raw_target: &str) -> Result<Self, OpenErr> {
        let target = akort_proto::strip_windows_verbatim_drive(raw_target.trim());
        if target.is_empty() || target.chars().any(char::is_control) {
            return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata));
        }
        let target_path = Path::new(target);
        let mut cur = if target_path.is_absolute() {
            Self::open_target_root(target_path)?
        } else {
            self.clone_handle()?
        };
        for comp in target_path.components() {
            match comp {
                Component::CurDir => {}
                Component::RootDir if target_path.is_absolute() => {}
                #[cfg(not(unix))]
                Component::Prefix(_) if target_path.is_absolute() => {}
                Component::RootDir | Component::Prefix(_) => {
                    return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata));
                }
                Component::ParentDir => {
                    cur = cur
                        .pop_parent()?
                        .ok_or(OpenErr::Io(WorktreeIoError::InvalidMetadata))?;
                }
                Component::Normal(seg) => cur = cur.open_child_dir(seg)?,
            }
        }
        Ok(cur)
    }

    pub(super) fn parent(&self) -> Result<Option<Self>, WorktreeIoError> {
        match self.pop_parent() {
            Ok(v) => Ok(v),
            Err(OpenErr::NotFound) => Ok(None),
            Err(OpenErr::Io(e)) => Err(e),
        }
    }
}
