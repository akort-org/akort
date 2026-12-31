//! Opens one user's folders and files without following a link; never opens anything for writing.

use std::ffi::OsString;
#[cfg(unix)]
use std::fs::{File, Metadata};
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use akort_daemon_kernel::login_files::LoginFiles;
use zeroize::Zeroizing;

#[cfg(unix)]
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;

use crate::routing::provider_port::AccountProviders;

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
    #[error("must be non-empty without NUL bytes")]
    EmptyOrNul,
    #[error("must be an absolute path")]
    NotAbsolute,
    #[error("must not contain `.` or `..` components")]
    DotComponent,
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
    #[error("holds a login that cannot be used: {0}")]
    Login(&'static str),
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

/// Device and inode of a file that was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileId(u64, u64);

pub(super) type IdentifiedBytes = (FileId, Zeroizing<Vec<u8>>);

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

/// Without the trailing slash or `/.` that would make the kernel follow a last component opened with `O_NOFOLLOW`.
pub(super) fn plain_absolute(path: &Path) -> Result<PathBuf, Problem> {
    let raw = path.as_os_str();
    if raw.is_empty() || raw.as_encoded_bytes().contains(&0) {
        return Err(Problem::EmptyOrNul);
    }
    if !path.is_absolute() {
        return Err(Problem::NotAbsolute);
    }
    if path
        .components()
        .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err(Problem::DotComponent);
    }
    Ok(path.components().collect())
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
        let path = plain_absolute(path).map_err(|problem| Refused::new(path, problem))?;
        let opened = rustix::fs::open(&path, DIR_FLAGS, Mode::empty())
            .map_err(|error| Refused::io(&path, error))?;
        Self::checked(opened, &path, path.clone(), uid, rule)
    }

    /// The last component must not be a link, however `path` is written.
    pub(super) fn open_exact(path: &Path, uid: u32, rule: FolderRule) -> Result<Self, Refused> {
        let path = plain_absolute(path).map_err(|problem| Refused::new(path, problem))?;
        let opened = rustix::fs::open(&path, DIR_FLAGS | OFlags::NOFOLLOW, Mode::empty())
            .map_err(|error| refusal(rustix::fs::CWD, &path, error))?;
        Self::checked(opened, &path, path.clone(), uid, rule)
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
            if self.may_be_folder(entry.file_name(), entry.file_type()) {
                use std::os::unix::ffi::OsStringExt;
                children.names.push(OsString::from_vec(name.to_vec()));
            }
        }
        children.names.sort();
        Ok(children)
    }

    /// Some file systems list no types; an entry that cannot be examined is kept, so that opening it names the error.
    pub(super) fn may_be_folder(&self, name: &std::ffi::CStr, listed: FileType) -> bool {
        let found = match listed {
            FileType::Unknown => rustix::fs::statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW)
                .map(|stat| FileType::from_raw_mode(stat.st_mode)),
            known => Ok(known),
        };
        found.is_err() || matches!(found, Ok(FileType::Directory | FileType::Symlink))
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

    pub(in crate::routing) fn read_file(
        &self,
        name: &Path,
        max: usize,
        budget: &mut usize,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Refused> {
        let read = self.read_identified(name, max, budget)?;
        Ok(read.map(|(_, bytes)| bytes))
    }

    /// Reads up to `max` bytes and takes them off `budget`; the one buffer is never moved and is zeroed on drop.
    /// The id is that of the very file the bytes come from, because both are read through one open file.
    pub(super) fn read_identified(
        &self,
        name: &Path,
        max: usize,
        budget: &mut usize,
    ) -> Result<Option<IdentifiedBytes>, Refused> {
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
        Ok(Some((FileId(meta.dev(), meta.ino()), bytes)))
    }

    /// The login the provider works out for itself, with its sign-in mark; `None` when the plain files decide it.
    pub(super) fn derived_login(
        &self,
        port: &dyn AccountProviders,
        provider: &str,
    ) -> Result<Option<(LoginFiles, [u8; 32])>, Refused> {
        port.derived_login(provider, self.file.as_fd())
            .map_err(|reason| Refused::new(&self.path, Problem::Login(reason)))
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

    pub(super) fn read_identified(
        &self,
        _name: &Path,
        _max: usize,
        _budget: &mut usize,
    ) -> Result<Option<IdentifiedBytes>, Refused> {
        match self.never {}
    }

    pub(super) fn derived_login(
        &self,
        _port: &dyn AccountProviders,
        _provider: &str,
    ) -> Result<Option<(LoginFiles, [u8; 32])>, Refused> {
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
