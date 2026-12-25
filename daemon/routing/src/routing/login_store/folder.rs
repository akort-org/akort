//! Opens one user's folders and files without following a link; never opens anything for writing.

use std::ffi::OsString;
#[cfg(unix)]
use std::fs::{File, Metadata};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::path::Component;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

#[cfg(unix)]
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;

/// Every rule also demands that the entry belongs to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderRule {
    OwnedByUser,
    /// Not writable by others, nor by a group other than the user's private one.
    ClosedToOthers,
}

/// Why an entry was not used; holds no file content and no link target.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{name} {problem}")]
pub struct Refused {
    pub name: String,
    pub problem: Problem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Problem {
    #[error("is not a single file or folder name")]
    BadName,
    #[error("must not be a symlink")]
    Link,
    #[error("must be a directory")]
    NotAFolder,
    #[error("must be a regular file")]
    NotAFile,
    #[error("belongs to another user")]
    ForeignOwner,
    #[error("can be changed by other users")]
    WritableByOthers,
    #[error("exceeds {max} bytes")]
    TooLarge { max: usize },
    #[error("was not read, because the login files read so far reached the limit")]
    OverBudget,
    #[error("changed while it was read")]
    Changed,
    #[error("cannot be read: {0}")]
    Unreadable(std::io::ErrorKind),
    #[error("cannot be verified as private on this platform")]
    UnsupportedPlatform,
}

impl Refused {
    pub(super) fn new(name: impl AsRef<Path>, problem: Problem) -> Self {
        Self {
            name: name.as_ref().display().to_string(),
            problem,
        }
    }

    #[cfg(unix)]
    fn io(name: impl AsRef<Path>, error: impl Into<std::io::Error>) -> Self {
        Self::new(name, Problem::Unreadable(error.into().kind()))
    }
}

/// The sorted entries of a folder that may be folders themselves; links are listed so that opening one names it.
#[derive(Debug)]
pub struct Children {
    pub names: Vec<OsString>,
    /// `false`: the folder holds more entries than were looked at.
    pub complete: bool,
}

/// An open folder that passed its rule; everything below it is opened under the same uid and rule.
#[derive(Debug)]
pub struct CheckedDir {
    #[cfg(unix)]
    file: File,
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    rule: FolderRule,
    #[cfg(not(unix))]
    never: std::convert::Infallible,
    path: PathBuf,
}

/// Opens `components` below `base` one by one, never through a link; `None` when one of them does not exist.
/// Only `base` itself may be reached through links.
pub fn open_dir_below(
    base: &Path,
    components: &[impl AsRef<Path>],
    uid: u32,
    rule: FolderRule,
) -> Result<Option<CheckedDir>, Refused> {
    CheckedDir::open_base(base, uid, rule)?.open_below(components)
}

#[cfg(unix)]
pub(super) fn single_name(name: &Path) -> Result<&Path, Refused> {
    let mut parts = name.components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(only)), None)
            if only == name.as_os_str() && !only.as_encoded_bytes().contains(&0) =>
        {
            Ok(name)
        }
        _ => Err(Refused::new(name, Problem::BadName)),
    }
}

#[cfg(unix)]
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

/// The user's group counts as private only when it is the primary group and carries the user's own number.
#[cfg(unix)]
pub(super) fn writable_by_others(mode: u32, gid: u32, uid: u32, primary_gid: u32) -> bool {
    let private_group = gid == primary_gid && gid == uid;
    mode & 0o002 != 0 || (mode & 0o020 != 0 && !private_group)
}

#[cfg(unix)]
fn check_entry(name: &Path, meta: &Metadata, uid: u32, rule: FolderRule) -> Result<(), Refused> {
    if meta.uid() != uid {
        return Err(Refused::new(name, Problem::ForeignOwner));
    }
    let primary_gid = rustix::process::getegid().as_raw();
    if rule == FolderRule::ClosedToOthers
        && writable_by_others(meta.mode(), meta.gid(), uid, primary_gid)
    {
        return Err(Refused::new(name, Problem::WritableByOthers));
    }
    Ok(())
}

#[cfg(unix)]
impl CheckedDir {
    fn checked(
        opened: impl Into<File>,
        name: &Path,
        path: PathBuf,
        uid: u32,
        rule: FolderRule,
    ) -> Result<Self, Refused> {
        let file = opened.into();
        let meta = file.metadata().map_err(|e| Refused::io(name, e))?;
        if !meta.is_dir() {
            return Err(Refused::new(name, Problem::NotAFolder));
        }
        check_entry(name, &meta, uid, rule)?;
        Ok(Self {
            file,
            uid,
            rule,
            path,
        })
    }

    /// `path` may be reached through links, such as a home folder under a linked `/home`.
    pub fn open_base(path: &Path, uid: u32, rule: FolderRule) -> Result<Self, Refused> {
        let opened = rustix::fs::open(path, DIR_FLAGS, Mode::empty())
            .map_err(|error| Refused::io(path, error))?;
        Self::checked(opened, path, path.to_path_buf(), uid, rule)
    }

    /// The last component must not be a link; `path` must not end in a slash.
    pub(super) fn open_exact(path: &Path, uid: u32, rule: FolderRule) -> Result<Self, Refused> {
        let opened = rustix::fs::open(path, DIR_FLAGS | OFlags::NOFOLLOW, Mode::empty())
            .map_err(|error| refusal(rustix::fs::CWD, path, error))?;
        Self::checked(opened, path, path.to_path_buf(), uid, rule)
    }

    pub fn open_child(&self, name: &Path) -> Result<Option<Self>, Refused> {
        let flags = DIR_FLAGS | OFlags::NOFOLLOW;
        match rustix::fs::openat(&self.file, single_name(name)?, flags, Mode::empty()) {
            Ok(opened) => {
                Self::checked(opened, name, self.path.join(name), self.uid, self.rule).map(Some)
            }
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(refusal(&self.file, name, error)),
        }
    }

    /// The folder that really holds this one, whatever path led here.
    pub(super) fn parent(&self) -> Result<Self, Refused> {
        let path = self.path.join("..");
        let opened = rustix::fs::openat(&self.file, "..", DIR_FLAGS, Mode::empty())
            .map_err(|error| Refused::io(&path, error))?;
        Self::checked(opened, &path, path.clone(), self.uid, self.rule)
    }

    /// Reads at most `max_entries` names before it sorts them.
    pub fn children(&self, max_entries: usize) -> Result<Children, Refused> {
        let failed = |error: Errno| Refused::io(&self.path, error);
        let mut children = Children {
            names: Vec::new(),
            complete: true,
        };
        let mut looked_at = 0;
        for entry in rustix::fs::Dir::read_from(&self.file).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            if looked_at == max_entries {
                children.complete = false;
                break;
            }
            looked_at += 1;
            if matches!(
                entry.file_type(),
                FileType::Directory | FileType::Symlink | FileType::Unknown
            ) {
                use std::os::unix::ffi::OsStringExt;
                children.names.push(OsString::from_vec(name.to_vec()));
            }
        }
        children.names.sort();
        Ok(children)
    }

    /// A regular file that passes this folder's rule, opened read-only; `None` when it does not exist.
    pub fn open_file(&self, name: &Path) -> Result<Option<File>, Refused> {
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
        let file: File =
            match rustix::fs::openat(&self.file, single_name(name)?, flags, Mode::empty()) {
                Ok(opened) => opened.into(),
                Err(Errno::NOENT) => return Ok(None),
                Err(error) => return Err(refusal(&self.file, name, error)),
            };
        let meta = file.metadata().map_err(|e| Refused::io(name, e))?;
        if !meta.is_file() {
            return Err(Refused::new(name, Problem::NotAFile));
        }
        check_entry(name, &meta, self.uid, self.rule)?;
        Ok(Some(file))
    }

    /// Reads up to `max` bytes and takes them off `budget`; the one buffer is never moved and is zeroed on drop.
    pub(in crate::routing) fn read_file(
        &self,
        name: &Path,
        max: usize,
        budget: &mut usize,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Refused> {
        use std::io::Read;

        let Some(mut file) = self.open_file(name)? else {
            return Ok(None);
        };
        let meta = file.metadata().map_err(|e| Refused::io(name, e))?;
        let size = usize::try_from(meta.len())
            .ok()
            .filter(|size| *size <= max)
            .ok_or_else(|| Refused::new(name, Problem::TooLarge { max }))?;
        *budget = budget
            .checked_sub(size)
            .ok_or_else(|| Refused::new(name, Problem::OverBudget))?;
        let mut bytes = Zeroizing::new(vec![0; size + 1]);
        let mut filled = 0;
        while filled <= size {
            match file.read(&mut bytes[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Refused::io(name, error)),
            }
        }
        if filled > size {
            return Err(Refused::new(name, Problem::Changed));
        }
        bytes.truncate(filled);
        Ok(Some(bytes))
    }

    fn try_clone(&self) -> Result<Self, Refused> {
        let cloned = self.file.try_clone();
        Ok(Self {
            file: cloned.map_err(|error| Refused::io(&self.path, error))?,
            uid: self.uid,
            rule: self.rule,
            path: self.path.clone(),
        })
    }

    pub fn metadata(&self) -> std::io::Result<Metadata> {
        self.file.metadata()
    }

    pub(super) fn file(&self) -> &File {
        &self.file
    }
}

/// Names a link as such: with `O_DIRECTORY`, Linux reports one as "not a directory".
#[cfg(unix)]
fn refusal(dir: impl rustix::fd::AsFd, name: &Path, error: Errno) -> Refused {
    if !matches!(error, Errno::LOOP | Errno::NOTDIR | Errno::MLINK) {
        return Refused::io(name, error);
    }
    let is_link = error != Errno::NOTDIR
        || rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink);
    let problem = if is_link {
        Problem::Link
    } else {
        Problem::NotAFolder
    };
    Refused::new(name, problem)
}

#[cfg(not(unix))]
impl CheckedDir {
    pub fn open_base(path: &Path, _uid: u32, _rule: FolderRule) -> Result<Self, Refused> {
        Err(Refused::new(path, Problem::UnsupportedPlatform))
    }

    pub(super) fn open_exact(path: &Path, uid: u32, rule: FolderRule) -> Result<Self, Refused> {
        Self::open_base(path, uid, rule)
    }

    pub fn open_child(&self, _name: &Path) -> Result<Option<Self>, Refused> {
        match self.never {}
    }

    pub(super) fn parent(&self) -> Result<Self, Refused> {
        match self.never {}
    }

    pub fn children(&self, _max_entries: usize) -> Result<Children, Refused> {
        match self.never {}
    }

    pub fn open_file(&self, _name: &Path) -> Result<Option<std::fs::File>, Refused> {
        match self.never {}
    }

    pub(in crate::routing) fn read_file(
        &self,
        _name: &Path,
        _max: usize,
        _budget: &mut usize,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Refused> {
        match self.never {}
    }

    fn try_clone(&self) -> Result<Self, Refused> {
        match self.never {}
    }

    pub fn metadata(&self) -> std::io::Result<std::fs::Metadata> {
        match self.never {}
    }
}

impl CheckedDir {
    /// `None` when one of `components` does not exist.
    pub fn open_below(
        &self,
        components: &[impl AsRef<Path>],
    ) -> Result<Option<CheckedDir>, Refused> {
        let mut dir = self.try_clone()?;
        for component in components {
            match dir.open_child(component.as_ref())? {
                Some(child) => dir = child,
                None => return Ok(None),
            }
        }
        Ok(Some(dir))
    }

    /// The path this folder was reached by, for messages.
    pub fn path(&self) -> &Path {
        &self.path
    }
}
