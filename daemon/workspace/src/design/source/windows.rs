// SPDX-License-Identifier: AGPL-3.0-only
//! Pinned walk: every component is opened as itself and held without `FILE_SHARE_DELETE`.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, ReadDir};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsHandle;
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Foundation::{ERROR_DIRECTORY, ERROR_PATH_NOT_FOUND, GENERIC_READ};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
};

use super::{EntryKind, SourceError, Step};

/// The folders between the root and a file.
pub(super) type Pins = Vec<File>;

pub(super) struct Root {
    /// Verbatim spelling of the root.
    path: PathBuf,
    /// Every folder from the volume down to the root, which is last; never empty.
    chain: Vec<File>,
}

impl Root {
    pub(super) fn open(root: &Path, step: &dyn Fn(Step)) -> Result<Self, SourceError> {
        let (path, chain) = open_root_chain(root)?;
        step(Step::RootOpened);
        let root = Self { path, chain };
        refuse_reparse_points(&root.chain)?;
        if path_identity(&root.path)? != file_identity(root.dir())? {
            return Err(SourceError::RootChanged);
        }
        Ok(root)
    }

    pub(super) fn open_file(
        &self,
        segments: &[&str],
        step: &dyn Fn(Step),
    ) -> Result<(File, Pins), SourceError> {
        let (path, pins) = self.open_parent(segments, step)?;
        let file = open_pinned(&path, GENERIC_READ)?;
        if kind_of(&file)? != EntryKind::File {
            return Err(SourceError::NotFile);
        }
        self.verify_beneath(&pins, &file)?;
        Ok((file, pins))
    }

    /// `None` when nothing is there; a reparse point is an error.
    pub(super) fn probe(
        &self,
        segments: &[&str],
        step: &dyn Fn(Step),
    ) -> Result<Option<EntryKind>, SourceError> {
        let (path, pins) = match self.open_parent(segments, step) {
            Ok(parent) => parent,
            Err(SourceError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        match open_unpinned(&path) {
            Ok(file) => {
                let kind = kind_of(&file)?;
                self.verify_beneath(&pins, &file)?;
                Ok(Some(kind))
            }
            Err(SourceError::NotFound) => {
                self.refuse_converted(&pins)?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn entries(
        &self,
        segments: &[&str],
        step: &dyn Fn(Step),
    ) -> Result<Entries<'_>, SourceError> {
        let (folder, pins) = self.walk(segments, step)?;
        let stream = std::fs::read_dir(&folder).map_err(|e| io(&e))?;
        Ok(Entries {
            root: self,
            folder,
            pins,
            stream,
        })
    }

    fn dir(&self) -> &File {
        &self.chain[self.chain.len() - 1]
    }

    /// The path of the last segment and the pinned folders above it.
    fn open_parent(
        &self,
        segments: &[&str],
        step: &dyn Fn(Step),
    ) -> Result<(PathBuf, Pins), SourceError> {
        let (name, parents) = segments.split_last().ok_or(SourceError::Empty)?;
        let (folder, pins) = self.walk(parents, step).map_err(SourceError::on_the_way)?;
        Ok((verbatim_child(&folder, OsStr::new(name)), pins))
    }

    fn walk(&self, segments: &[&str], step: &dyn Fn(Step)) -> Result<(PathBuf, Pins), SourceError> {
        let mut folder = self.path.clone();
        let mut pins = Vec::with_capacity(segments.len());
        for (index, segment) in segments.iter().enumerate() {
            folder = verbatim_child(&folder, OsStr::new(segment));
            pins.push(open_pinned_dir(&folder)?);
            step(Step::Folder(index + 1));
        }
        Ok((folder, pins))
    }

    /// Pinning stops renames, but an empty folder can still be turned into a junction in place.
    fn refuse_converted(&self, pins: &[File]) -> Result<(), SourceError> {
        refuse_reparse_points(&self.chain)?;
        refuse_reparse_points(pins)
    }

    /// The open handle must be a strict descendant of the root, by canonical path and file identity.
    fn verify_beneath(&self, pins: &[File], file: &File) -> Result<(), SourceError> {
        self.refuse_converted(pins)?;
        let canon_root =
            crate::ipc::final_path_by_handle(self.dir().as_handle()).map_err(|e| io(&e))?;
        let canon_file = crate::ipc::final_path_by_handle(file.as_handle()).map_err(|e| io(&e))?;
        if !canon_file.starts_with(&canon_root)
            || canon_file == canon_root
            || path_identity(&canon_file)? != file_identity(file)?
            || path_identity(&canon_root)? != file_identity(self.dir())?
        {
            return Err(SourceError::Symlink);
        }
        Ok(())
    }
}

pub(super) struct Entries<'a> {
    root: &'a Root,
    folder: PathBuf,
    pins: Pins,
    stream: ReadDir,
}

impl Entries<'_> {
    /// The stream was opened by path, so the folders are checked again after every advance.
    pub(super) fn next(&mut self, step: &dyn Fn(Step)) -> Result<Option<OsString>, SourceError> {
        let entry = self.stream.next();
        self.root.refuse_converted(&self.pins)?;
        let Some(entry) = entry else {
            return Ok(None);
        };
        let name = entry.map_err(|e| io(&e))?.file_name();
        step(Step::Name);
        Ok(Some(name))
    }

    pub(super) fn kind(&self, name: &OsStr) -> Result<Option<EntryKind>, SourceError> {
        match self.verified_kind(name) {
            Ok(kind) => Ok(Some(kind)),
            Err(SourceError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn verified_kind(&self, name: &OsStr) -> Result<EntryKind, SourceError> {
        let child = open_unpinned(&verbatim_child(&self.folder, name))?;
        let kind = kind_of(&child)?;
        self.root.verify_beneath(&self.pins, &child)?;
        Ok(kind)
    }
}

fn io(error: &std::io::Error) -> SourceError {
    let not_found = [ERROR_PATH_NOT_FOUND as i32, ERROR_DIRECTORY as i32];
    if error.kind() == std::io::ErrorKind::NotFound
        || error
            .raw_os_error()
            .is_some_and(|code| not_found.contains(&code))
    {
        return SourceError::NotFound;
    }
    SourceError::other_io(error)
}

/// Opens `path` itself, sharing read and write but not delete, so the handle pins its name.
fn open_pinned(path: &Path, access: u32) -> Result<File, SourceError> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| io(&e))
}

/// Opens `path` itself for its attributes only, without keeping others from changing it.
fn open_unpinned(path: &Path) -> Result<File, SourceError> {
    OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| io(&e))
}

fn kind_of(file: &File) -> Result<EntryKind, SourceError> {
    let meta = file.metadata().map_err(|e| io(&e))?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Err(SourceError::Symlink)
    } else if meta.is_dir() {
        Ok(EntryKind::Dir)
    } else if meta.is_file() {
        Ok(EntryKind::File)
    } else {
        Err(SourceError::Special)
    }
}

fn refuse_reparse_points(folders: &[File]) -> Result<(), SourceError> {
    folders
        .iter()
        .try_for_each(|folder| kind_of(folder).map(drop))
}

/// `FILE_TRAVERSE` already counts as read access for sharing, so a folder needs no list permission to be pinned.
pub(super) fn open_pinned_dir(path: &Path) -> Result<File, SourceError> {
    let dir = open_pinned(path, FILE_TRAVERSE | FILE_READ_ATTRIBUTES)?;
    match kind_of(&dir)? {
        EntryKind::Dir => Ok(dir),
        EntryKind::File => Err(SourceError::NotDirectory),
    }
}

fn file_identity(file: &File) -> Result<(u64, u64), SourceError> {
    let info = winapi_util::file::information(file).map_err(|e| io(&e))?;
    let (serial, index) = (info.volume_serial_number(), info.file_index());
    if !akort_daemon_kernel::fsutil::is_unique_file_id(serial, index) {
        return Err(SourceError::Unsupported);
    }
    Ok((serial, index))
}

fn path_identity(path: &Path) -> Result<(u64, u64), SourceError> {
    file_identity(&open_unpinned(path)?)
}

/// Splits an absolute disk or UNC path into a verbatim root (`\\?\C:\`, `\\?\UNC\server\share\`) and names.
pub(super) fn to_verbatim(absolute: &Path) -> Result<(OsString, Vec<OsString>), SourceError> {
    let has_separator = |name: &OsStr| {
        name.encode_wide()
            .any(|unit| unit == u16::from(b'/') || unit == u16::from(b'\\'))
    };
    let mut components = absolute.components().peekable();
    let (mut root, share_root) = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => (
                OsString::from(format!(r"\\?\{}:", char::from(drive))),
                false,
            ),
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                if server.is_empty()
                    || share.is_empty()
                    || has_separator(server)
                    || has_separator(share)
                {
                    return Err(SourceError::Unsupported);
                }
                let mut unc = OsString::from(r"\\?\UNC\");
                unc.push(server);
                unc.push(r"\");
                unc.push(share);
                (unc, true)
            }
            Prefix::DeviceNS(_) | Prefix::Verbatim(_) => return Err(SourceError::Unsupported),
        },
        _ => return Err(SourceError::Unsupported),
    };
    // A share is always rooted, but `\\?\UNC\server\share` without a trailing `\` yields no `RootDir`.
    if components.next_if_eq(&Component::RootDir).is_none() && !share_root {
        return Err(SourceError::Unsupported);
    }
    root.push(r"\");
    let mut names = Vec::new();
    for component in components {
        match component {
            Component::Normal(name) if has_separator(name) => return Err(SourceError::BadSegment),
            Component::Normal(name) => names.push(name.to_owned()),
            Component::CurDir => return Err(SourceError::BadSegment),
            Component::ParentDir => return Err(SourceError::Traversal),
            Component::Prefix(_) | Component::RootDir => return Err(SourceError::Unsupported),
        }
    }
    Ok((root, names))
}

/// Appends one validated name as text, so `PathBuf::push` never reparses a verbatim path.
pub(super) fn verbatim_child(parent: &Path, name: &OsStr) -> PathBuf {
    let mut child = parent.as_os_str().to_owned();
    if parent.as_os_str().encode_wide().last() != Some(u16::from(b'\\')) {
        child.push(r"\");
    }
    child.push(name);
    child.into()
}

/// Opens and holds every folder from the volume or UNC share down to `root`, which is the last handle.
pub(super) fn open_root_chain(root: &Path) -> Result<(PathBuf, Vec<File>), SourceError> {
    if root.as_os_str().is_empty() {
        return Err(SourceError::Empty);
    }
    for component in root.components() {
        match component {
            Component::ParentDir => return Err(SourceError::Traversal),
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(_)
                | Prefix::VerbatimDisk(_)
                | Prefix::UNC(..)
                | Prefix::VerbatimUNC(..) => {}
                Prefix::DeviceNS(_) | Prefix::Verbatim(_) => return Err(SourceError::Unsupported),
            },
            Component::RootDir | Component::CurDir | Component::Normal(_) => {}
        }
    }
    // `absolute` also resolves drive-relative (`C:dir`) and rooted (`\dir`) roots; `..` is refused above.
    let absolute = std::path::absolute(root).map_err(|e| io(&e))?;
    let (volume, names) = to_verbatim(&absolute)?;
    let mut current = PathBuf::from(volume);
    let mut held = vec![open_pinned_dir(&current)?];
    for name in &names {
        current = verbatim_child(&current, name);
        held.push(open_pinned_dir(&current)?);
    }
    Ok((current, held))
}
