//! Private files reached only through open folder descriptors, so no path is followed through a link or swapped midway.
#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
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
    /// No access at all (0700).
    StrictPrivate,
    /// Readable by others, never writable.
    ClosedToOthers,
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
        _ => Ok(()),
    }
}

/// Walks `components` below `base` without following a link; every folder must be ours and 0700, the last as `leaf_perm` says.
pub fn open_pinned_dir_with_leaf(
    base: &Path,
    components: &[&str],
    create: bool,
    leaf_perm: LeafPerm,
) -> Result<Option<OwnedFd>, PoolError> {
    use rustix::fs::{Mode, OFlags, fchmod, mkdirat, open, openat};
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
    let flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let map_err = |label: &str, err: Errno| match err {
        Errno::LOOP | Errno::NOTDIR | Errno::MLINK => refuse(format!(
            "{label} must be a private directory, not a symlink"
        )),
        other => refuse(format!("opening {label}: {other}")),
    };
    let mut cur = match open(base, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(err) => return Err(map_err(&base.display().to_string(), err)),
    };
    check_dir_fd(
        cur.as_fd(),
        &base.display().to_string(),
        uid,
        LeafPerm::StrictPrivate,
    )?;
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
        let next = match openat(&cur, comp, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(err) => return Err(map_err(comp, err)),
        };
        if created_now {
            fchmod(&next, Mode::RWXU).map_err(|e| refuse(format!("chmod {comp} 0700: {e}")))?;
        }
        let perm = if idx + 1 == components.len() {
            leaf_perm
        } else {
            LeafPerm::StrictPrivate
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

/// Writes and syncs a 0600 temp file beside `name` and returns its name; the caller publishes or removes it.
pub fn stage_private_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    bytes: &[u8],
) -> Result<String, PoolError> {
    use rustix::fs::{AtFlags, Mode, OFlags, fchmod, openat, unlinkat};
    validate_single_name(name)?;
    let temp = format!(".{name}.tmp.{}", uuid::Uuid::now_v7());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR;
    let mut file = File::from(
        openat(dir_fd, &temp, flags, mode)
            .map_err(|e| launch_err(format!("staging {name}: {e}")))?,
    );
    let res = fchmod(&file, mode)
        .map_err(|e| launch_err(format!("chmod {name}: {e}")))
        .and_then(|()| {
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|e| launch_err(format!("writing {name}: {e}")))
        });
    drop(file);
    if let Err(err) = res {
        let _ = unlinkat(dir_fd, &temp, AtFlags::empty());
        return Err(err);
    }
    Ok(temp)
}

/// Renames a staged file to `name` in the same folder and syncs the folder.
pub fn publish_staged_file_at(
    dir_fd: BorrowedFd<'_>,
    temp: &str,
    name: &str,
) -> Result<(), PoolError> {
    use rustix::fs::{fsync, renameat};
    validate_single_name(name)?;
    renameat(dir_fd, temp, dir_fd, name)
        .map_err(|e| launch_err(format!("publishing {name}: {e}")))?;
    fsync(dir_fd).map_err(|e| launch_err(format!("syncing dir for {name}: {e}")))
}

/// Stages and publishes `name`, leaving no temp file behind on failure.
pub fn write_private_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    bytes: &[u8],
) -> Result<(), PoolError> {
    use rustix::fs::{AtFlags, unlinkat};
    let temp = stage_private_file_at(dir_fd, name, bytes)?;
    if let Err(err) = publish_staged_file_at(dir_fd, &temp, name) {
        let _ = unlinkat(dir_fd, &temp, AtFlags::empty());
        return Err(err);
    }
    Ok(())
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
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| launch_err(format!("reading {name}: {e}")))?;
    (bytes.len() as u64 <= max_bytes)
        .then_some(Some(bytes))
        .ok_or_else(|| refuse(format!("{name} exceeds {max_bytes} bytes")))
}

#[cfg(test)]
#[path = "private_dir_tests.rs"]
mod tests;
