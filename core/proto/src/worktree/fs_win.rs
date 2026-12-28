// SPDX-License-Identifier: AGPL-3.0-only

//! Windows pinned directory handles and reparse-point checks for git worktree inspection.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt as _, OpenOptionsExt as _},
    io::AsRawHandle as _,
};
use std::path::{Component, Path, PathBuf, Prefix};
use windows_sys::Win32::{
    Foundation::GENERIC_READ,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_TRAVERSE, GetFileInformationByHandle,
    },
};

use super::WorktreeIoError;
use super::fs::{DirHandle, DotGitKind, OpenErr, opt_open, read_bounded_utf8};

pub(super) fn is_windows_reparse(meta: &fs::Metadata) -> bool {
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || meta.file_type().is_symlink()
}

#[allow(unsafe_code)]
fn windows_file_id(file: &File) -> Result<(u32, u32, u32), WorktreeIoError> {
    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is POD and `file` is an open handle.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(WorktreeIoError::Io);
    }
    let idx = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if info.dwVolumeSerialNumber == 0 || idx == 0 || idx == u64::MAX {
        return Err(WorktreeIoError::Io);
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

impl DirHandle {
    fn open_pinned(path: &Path, access: u32) -> Result<File, OpenErr> {
        // Withhold FILE_SHARE_DELETE so held ancestor handles block rename/delete swaps into reparse points.
        fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| {
                if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) {
                    OpenErr::NotFound
                } else {
                    OpenErr::Io(WorktreeIoError::Io)
                }
            })
    }

    fn open_pinned_dir(path: &Path) -> Result<File, OpenErr> {
        let h = Self::open_pinned(path, FILE_TRAVERSE | FILE_READ_ATTRIBUTES)?;
        let meta = h.metadata().map_err(|_| OpenErr::Io(WorktreeIoError::Io))?;
        if is_windows_reparse(&meta) {
            Err(OpenErr::Io(WorktreeIoError::UnsafeSymlink))
        } else if !meta.is_dir() {
            Err(OpenErr::Io(WorktreeIoError::InvalidMetadata))
        } else {
            Ok(h)
        }
    }

    fn clone_pinned(handles: &[File]) -> Result<Vec<File>, OpenErr> {
        handles
            .iter()
            .map(|f| f.try_clone().map_err(|_| OpenErr::Io(WorktreeIoError::Io)))
            .collect()
    }

    pub(super) fn open_target_root(target: &Path) -> Result<Self, OpenErr> {
        let (mut comps, mut root) = (target.components(), PathBuf::new());
        let share_root = match comps.next() {
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
            {
                root.push(p.as_os_str());
                false
            }
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) =>
            {
                root.push(p.as_os_str());
                true
            }
            _ => return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata)),
        };
        if comps.next() != Some(Component::RootDir) && !share_root {
            return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata));
        }
        root.push(Component::RootDir.as_os_str());
        Ok(Self {
            pinned_dirs: vec![Self::open_pinned_dir(&root)?],
            real_path: root,
        })
    }

    pub(super) fn clone_handle(&self) -> Result<Self, OpenErr> {
        Ok(Self {
            pinned_dirs: Self::clone_pinned(&self.pinned_dirs)?,
            real_path: self.real_path.clone(),
        })
    }

    pub(super) fn open_child_dir(&self, name: &OsStr) -> Result<Self, OpenErr> {
        if name.is_empty()
            || name
                .encode_wide()
                .any(|u| u == u16::from(b'/') || u == u16::from(b'\\'))
        {
            return Err(OpenErr::Io(WorktreeIoError::InvalidMetadata));
        }
        let next = self.real_path.join(name);
        let child = Self::open_pinned_dir(&next)?;
        let mut pinned_dirs = Self::clone_pinned(&self.pinned_dirs)?;
        pinned_dirs.push(child);
        Ok(Self {
            pinned_dirs,
            real_path: next,
        })
    }

    pub(super) fn stat_dot_git(&self) -> Result<DotGitKind, WorktreeIoError> {
        let Some(h) = opt_open(Self::open_pinned(
            &self.real_path.join(".git"),
            FILE_READ_ATTRIBUTES,
        ))?
        else {
            return Ok(DotGitKind::Missing);
        };
        let meta = h.metadata().map_err(|_| WorktreeIoError::Io)?;
        if is_windows_reparse(&meta) {
            Err(WorktreeIoError::UnsafeSymlink)
        } else if meta.is_dir() {
            self.open_dot_git_dir()?;
            Ok(DotGitKind::Directory)
        } else if meta.is_file() {
            Ok(DotGitKind::RegularFile)
        } else {
            Err(WorktreeIoError::NotRegularFile)
        }
    }

    pub(super) fn read_regular_file(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<String>, WorktreeIoError> {
        let Some(file) = opt_open(Self::open_pinned(&self.real_path.join(name), GENERIC_READ))?
        else {
            return Ok(None);
        };
        let meta = file.metadata().map_err(|_| WorktreeIoError::Io)?;
        if is_windows_reparse(&meta) {
            Err(WorktreeIoError::UnsafeSymlink)
        } else if !meta.is_file() {
            Err(WorktreeIoError::NotRegularFile)
        } else if meta.len() > max_bytes as u64 {
            Err(WorktreeIoError::InvalidMetadata)
        } else {
            read_bounded_utf8(file, meta.len() as usize, max_bytes).map(Some)
        }
    }

    pub(super) fn same_dir(&self, other: &Self) -> Result<bool, WorktreeIoError> {
        Ok(windows_file_id(
            self.pinned_dirs
                .last()
                .ok_or(WorktreeIoError::InvalidMetadata)?,
        )? == windows_file_id(
            other
                .pinned_dirs
                .last()
                .ok_or(WorktreeIoError::InvalidMetadata)?,
        )?)
    }

    pub(super) fn pop_parent(&self) -> Result<Option<Self>, OpenErr> {
        let mut real_path = self.real_path.clone();
        if self.pinned_dirs.len() <= 1 || !real_path.pop() {
            return Ok(None);
        }
        Ok(Some(Self {
            pinned_dirs: Self::clone_pinned(&self.pinned_dirs[..self.pinned_dirs.len() - 1])?,
            real_path,
        }))
    }
}
