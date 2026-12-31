//! Private files reached only through open folder descriptors, so no path is followed through a link or swapped midway.
#![cfg(unix)]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::pool::PoolError;

fn refuse(msg: impl std::fmt::Display) -> PoolError {
    PoolError::LaunchRefused(format!("private files: {msg}"))
}

fn launch_err(msg: impl std::fmt::Display) -> PoolError {
    PoolError::Launch(format!("private files: {msg}"))
}

fn validate_single_name(name: &str) -> Result<(), PoolError> {
    let valid = !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0']);
    valid
        .then_some(())
        .ok_or_else(|| refuse(format!("invalid path component {name:?}")))
}

/// What the last folder of a pinned path must refuse to others.
#[derive(Clone, Copy)]
pub enum LeafPerm {
    /// Any mode without group and other bits, so 0700 but also 0500; the owner bits are not checked.
    StrictPrivate,
    /// Any mode without the group and other write bits, such as 0755.
    ClosedToOthers,
    /// Exactly 0700, for the last folder and for every one above it.
    Exact,
}

fn check_dir_fd(
    fd: BorrowedFd<'_>,
    label: &str,
    uid: u32,
    perm: LeafPerm,
) -> Result<(), PoolError> {
    let st = rustix::fs::fstat(fd).map_err(|e| refuse(format!("fstat {label}: {e}")))?;
    if rustix::fs::FileType::from_raw_mode(st.st_mode) != rustix::fs::FileType::Directory {
        return Err(refuse(format!("{label} must be a directory")));
    } else if st.st_uid != uid {
        return Err(refuse(format!("{label} belongs to another user")));
    }
    match perm {
        LeafPerm::StrictPrivate if st.st_mode & 0o077 != 0 => {
            Err(refuse(format!("{label} must be private (0700)")))
        }
        LeafPerm::ClosedToOthers if st.st_mode & 0o022 != 0 => {
            Err(refuse(format!("{label} is writable by group or others")))
        }
        LeafPerm::Exact if st.st_mode & 0o7777 != 0o700 => {
            Err(refuse(format!("{label} must have exactly mode 0700")))
        }
        _ => Ok(()),
    }
}

const DIR_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC)
    .union(rustix::fs::OFlags::NONBLOCK);

fn open_dir_err(label: &str, err: rustix::io::Errno) -> PoolError {
    use rustix::io::Errno;
    match err {
        Errno::LOOP | Errno::NOTDIR | Errno::MLINK => refuse(format!(
            "{label} must be a private directory, not a symlink"
        )),
        other => refuse(format!("opening {label}: {other}")),
    }
}

/// Opens the folder `name` without following a link; `None` when it is missing.
pub fn open_private_dir_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    perm: LeafPerm,
) -> Result<Option<OwnedFd>, PoolError> {
    use rustix::fs::{Mode, openat};
    validate_single_name(name)?;
    let fd = match openat(dir_fd, name, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(err) => return Err(open_dir_err(name, err)),
    };
    check_dir_fd(fd.as_fd(), name, rustix::process::geteuid().as_raw(), perm)?;
    Ok(Some(fd))
}

/// Walks `components` below `base` without following a link; every folder must be ours and [`LeafPerm::StrictPrivate`] or, if asked, [`LeafPerm::Exact`], the last as `leaf_perm` says.
pub fn open_pinned_dir_with_leaf(
    base: &Path,
    components: &[&str],
    create: bool,
    leaf_perm: LeafPerm,
) -> Result<Option<OwnedFd>, PoolError> {
    use rustix::fs::{Mode, fchmod, mkdirat, open, openat};
    use rustix::io::Errno;
    use std::path::Component;
    if !base.is_absolute()
        || base
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(refuse(format!("invalid base directory {}", base.display())));
    }
    let uid = rustix::process::geteuid().as_raw();
    let above = match leaf_perm {
        LeafPerm::Exact => LeafPerm::Exact,
        LeafPerm::StrictPrivate | LeafPerm::ClosedToOthers => LeafPerm::StrictPrivate,
    };
    let mut cur = match open(base, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(err) => return Err(open_dir_err(&base.display().to_string(), err)),
    };
    check_dir_fd(cur.as_fd(), &base.display().to_string(), uid, above)?;
    for (idx, &comp) in components.iter().enumerate() {
        validate_single_name(comp)?;
        let mut created_now = false;
        if create {
            match mkdirat(&cur, comp, Mode::RWXU) {
                Ok(()) => created_now = true,
                Err(Errno::EXIST) => {}
                Err(Errno::LOOP | Errno::NOTDIR | Errno::ACCESS) => {
                    return Err(refuse(format!("cannot create private dir {comp}")));
                }
                Err(err) => return Err(launch_err(format!("creating private dir {comp}: {err}"))),
            }
        }
        let next = match openat(&cur, comp, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(err) => return Err(open_dir_err(comp, err)),
        };
        if created_now {
            fchmod(&next, Mode::RWXU).map_err(|e| refuse(format!("chmod {comp} 0700: {e}")))?;
        }
        let perm = if idx + 1 == components.len() {
            leaf_perm
        } else {
            above
        };
        check_dir_fd(next.as_fd(), comp, uid, perm)?;
        cur = next;
    }
    Ok(Some(cur))
}

/// The folder descriptor of a wholly private path; `None` when it is missing and `create` is off.
pub fn open_pinned_private_dir(
    base: &Path,
    components: &[&str],
    create: bool,
) -> Result<Option<OwnedFd>, PoolError> {
    open_pinned_dir_with_leaf(base, components, create, LeafPerm::StrictPrivate)
}

/// The names in the folder, without `.` and `..`, in no particular order.
pub fn list_names_at(dir_fd: BorrowedFd<'_>) -> Result<Vec<OsString>, PoolError> {
    let failed = |e: rustix::io::Errno| launch_err(format!("listing a private dir: {e}"));
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(dir_fd).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name != "." && name != ".." {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// A synced 0600 temp file in the folder it was staged in; dropping it unpublished removes it.
pub struct StagedFile<'fd> {
    dir_fd: BorrowedFd<'fd>,
    name: String,
    temp: Option<String>,
}

impl StagedFile<'_> {
    /// Renames the file to the name it was staged for, in the same folder, and syncs the folder.
    pub fn publish(mut self) -> Result<(), PoolError> {
        use rustix::fs::{fsync, renameat};
        let name = &self.name;
        if let Some(temp) = &self.temp {
            renameat(self.dir_fd, temp, self.dir_fd, name)
                .map_err(|e| launch_err(format!("publishing {name}: {e}")))?;
        }
        self.temp = None;
        fsync(self.dir_fd).map_err(|e| launch_err(format!("syncing dir for {}: {e}", self.name)))
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if let Some(temp) = self.temp.take()
            && let Err(error) =
                rustix::fs::unlinkat(self.dir_fd, &temp, rustix::fs::AtFlags::empty())
        {
            tracing::warn!(code = "private_staged_file_left", %temp, %error, "could not remove an unpublished file");
        }
    }
}

/// Writes and syncs a temp file that [`StagedFile::publish`] turns into `name`.
pub fn stage_private_file_at<'fd>(
    dir_fd: BorrowedFd<'fd>,
    name: &str,
    bytes: &[u8],
) -> Result<StagedFile<'fd>, PoolError> {
    use rustix::fs::{Mode, OFlags, fchmod, openat};
    validate_single_name(name)?;
    let temp = format!(".{name}.tmp.{}", uuid::Uuid::now_v7());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR;
    let mut file = File::from(
        openat(dir_fd, &temp, flags, mode)
            .map_err(|e| launch_err(format!("staging {name}: {e}")))?,
    );
    let staged = StagedFile {
        dir_fd,
        name: name.to_owned(),
        temp: Some(temp),
    };
    fchmod(&file, mode).map_err(|e| launch_err(format!("chmod {name}: {e}")))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| launch_err(format!("writing {name}: {e}")))?;
    Ok(staged)
}

/// Stages and publishes `name`, leaving no temp file behind on failure.
pub fn write_private_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    bytes: &[u8],
) -> Result<(), PoolError> {
    stage_private_file_at(dir_fd, name, bytes)?.publish()
}

/// Removes `name` if it exists; a folder is refused.
pub fn remove_file_at(dir_fd: BorrowedFd<'_>, name: &str) -> Result<(), PoolError> {
    use rustix::fs::{AtFlags, FileType, fsync, statat, unlinkat};
    use rustix::io::Errno;
    validate_single_name(name)?;
    match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(launch_err(format!("stat {name}: {e}"))),
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => {
            return Err(refuse(format!("{name} is a directory, not a file")));
        }
        Ok(_) => {}
    }
    match unlinkat(dir_fd, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(launch_err(format!("removing {name}: {e}"))),
    }
    fsync(dir_fd).map_err(|e| launch_err(format!("syncing dir for {name}: {e}")))
}

/// The bytes of the files directly in the folder; links and folders in it count nothing.
pub fn files_len_at(dir_fd: BorrowedFd<'_>) -> Result<u64, PoolError> {
    use rustix::fs::{AtFlags, FileType, statat};
    let mut total = 0_u64;
    for name in list_names_at(dir_fd)? {
        match statat(dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                total = total.saturating_add(u64::try_from(st.st_size).unwrap_or_default());
            }
            Ok(_) | Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(launch_err(format!("stat {}: {e}", name.display()))),
        }
    }
    Ok(total)
}

/// Bounds the descriptors one [`remove_tree_at`] holds open.
const MAX_TREE_DEPTH: u32 = 8;

/// Removes the folder `name` with all it holds; `name` itself must not be a link, and a link inside is removed, never followed.
pub fn remove_tree_at(dir_fd: BorrowedFd<'_>, name: &str) -> Result<(), PoolError> {
    validate_single_name(name)?;
    remove_tree(dir_fd, OsStr::new(name), MAX_TREE_DEPTH)
}

fn remove_tree(dir_fd: BorrowedFd<'_>, name: &OsStr, depth: u32) -> Result<(), PoolError> {
    use rustix::fs::{AtFlags, FileType, Mode, openat, statat, unlinkat};
    use rustix::io::Errno;
    let label = name.display();
    if depth == 0 {
        return Err(refuse(format!("{label} is nested too deeply to remove")));
    }
    let folder = match openat(dir_fd, name, DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(err) => return Err(open_dir_err(&label.to_string(), err)),
    };
    let gone = |result: Result<(), Errno>, what: &OsStr| match result {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(launch_err(format!("removing {}: {e}", what.display()))),
    };
    for entry in list_names_at(folder.as_fd())? {
        match statat(&folder, &entry, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => {
                remove_tree(folder.as_fd(), &entry, depth - 1)?;
            }
            Ok(_) => gone(unlinkat(&folder, &entry, AtFlags::empty()), &entry)?,
            Err(Errno::NOENT) => {}
            Err(e) => return Err(launch_err(format!("stat {}: {e}", entry.display()))),
        }
    }
    gone(unlinkat(dir_fd, name, AtFlags::REMOVEDIR), name)
}

/// Opens `name` only as our own regular file of at most `max_bytes` that no other user can write.
pub fn open_regular_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    max_bytes: u64,
) -> Result<Option<File>, PoolError> {
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;
    validate_single_name(name)?;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = match openat(dir_fd, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP | Errno::MLINK) => {
            return Err(refuse(format!("{name} must not be a symlink")));
        }
        Err(e) => return Err(refuse(format!("opening {name}: {e}"))),
    };
    let meta = file
        .metadata()
        .map_err(|e| refuse(format!("stat {name}: {e}")))?;
    let (uid, primary_gid) = (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    );
    let private_group = meta.gid() == primary_gid && meta.gid() == uid;
    if !meta.is_file() {
        return Err(refuse(format!("{name} must be a regular file")));
    } else if meta.uid() != uid {
        return Err(refuse(format!("{name} belongs to another user")));
    } else if meta.mode() & 0o002 != 0 || (meta.mode() & 0o020 != 0 && !private_group) {
        return Err(refuse(format!("{name} is writable by other users")));
    } else if meta.len() > max_bytes {
        return Err(refuse(format!("{name} exceeds {max_bytes} bytes")));
    }
    Ok(Some(file))
}

/// Reads what [`open_regular_file_at`] admits, bounded again while reading.
pub fn read_private_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, PoolError> {
    let Some(file) = open_regular_file_at(dir_fd, name, max_bytes)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| launch_err(format!("reading {name}: {e}")))?;
    (bytes.len() as u64 <= max_bytes)
        .then_some(Some(bytes))
        .ok_or_else(|| refuse(format!("{name} exceeds {max_bytes} bytes")))
}

#[cfg(test)]
#[path = "private_dir_tests.rs"]
mod tests;
