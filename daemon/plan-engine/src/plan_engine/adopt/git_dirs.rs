use crate::error::unsupported;

pub(super) const MAX_GIT_META_BYTES: usize = 64 * 1024;
pub(super) const MAX_GIT_INDEX_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_GIT_PACKED_REFS_BYTES: usize = 16 * 1024 * 1024;

pub(super) const SEALED_GIT_CONFIG: &str = "\
[core]
\trepositoryformatversion = 0
\tfilemode = true
\tbare = false
\tlogallrefupdates = false
\tsymlinks = true
\thooksPath = /dev/null
\tfsmonitor = false
\tattributesFile = /dev/null
\tquotePath = false
\tautocrlf = false
\tuntrackedCache = false
\tuseReplaceRefs = false
\tcommitGraph = false
";

#[doc(hidden)]
pub struct ValidatedGitDirs {
    #[doc(hidden)]
    pub git_dir: std::path::PathBuf,
    #[doc(hidden)]
    pub common_dir: std::path::PathBuf,
}

/// Non-blocking, symlink-refusing, bounded regular-file reader (rejects FIFOs, symlinks, sockets, devices, and oversized files).
pub(super) fn read_regular_file_bounded_with_mtime(
    path: &std::path::Path,
    max_bytes: usize,
) -> Result<(Vec<u8>, std::time::SystemTime), crate::error::Rejection> {
    use std::io::Read;
    let file = open_regular_nonblocking(path)?;
    let meta = file.metadata().map_err(|_| unsupported())?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return Err(unsupported());
    }
    let mtime = meta.modified().map_err(|_| unsupported())?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| unsupported())?;
    if buf.len() > max_bytes {
        return Err(unsupported());
    }
    Ok((buf, mtime))
}

pub(super) fn read_regular_file_bounded(
    path: &std::path::Path,
    max_bytes: usize,
) -> Result<Vec<u8>, crate::error::Rejection> {
    Ok(read_regular_file_bounded_with_mtime(path, max_bytes)?.0)
}

#[cfg(unix)]
fn open_regular_nonblocking(
    path: &std::path::Path,
) -> Result<std::fs::File, crate::error::Rejection> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, open};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = open(path, flags, Mode::empty()).map_err(|_| unsupported())?;
    let stat = fstat(&fd).map_err(|_| unsupported())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(unsupported());
    }
    Ok(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_regular_nonblocking(
    path: &std::path::Path,
) -> Result<std::fs::File, crate::error::Rejection> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| unsupported())?;
    if !meta.file_type().is_file() {
        return Err(unsupported());
    }
    std::fs::File::open(path).map_err(|_| unsupported())
}

pub(super) fn validate_symref_rel_path(
    symref: &str,
) -> Result<&std::path::Path, crate::error::Rejection> {
    if !symref.starts_with("refs/") || symref.contains('\0') {
        return Err(unsupported());
    }
    let rel = std::path::Path::new(symref);
    let mut count = 0usize;
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(_) => count += 1,
            _ => return Err(unsupported()),
        }
    }
    if count < 2 {
        return Err(unsupported());
    }
    Ok(rel)
}

/// Reads an optional regular file under `root` component-by-component with `O_NOFOLLOW | O_NONBLOCK`;
/// returns `Ok(None)` only on `ENOENT`, and fails closed on symlinks, FIFOs, or oversized files.
#[cfg(unix)]
pub(super) fn read_optional_regular_under_dir(
    root: &std::path::Path,
    rel: &std::path::Path,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, crate::error::Rejection> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, open, openat};
    use std::io::Read;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir_fd = open(root, dir_flags, Mode::empty()).map_err(|_| unsupported())?;
    let comps: Vec<&std::ffi::OsStr> = rel
        .components()
        .map(|c| match c {
            std::path::Component::Normal(name) => Ok(name),
            _ => Err(unsupported()),
        })
        .collect::<Result<_, _>>()?;
    let Some((leaf, parents)) = comps.split_last() else {
        return Err(unsupported());
    };
    for &parent in parents {
        match openat(&dir_fd, parent, dir_flags, Mode::empty()) {
            Ok(next) => dir_fd = next,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(_) => return Err(unsupported()),
        }
    }
    let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(&dir_fd, *leaf, file_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(unsupported()),
    };
    let stat = fstat(&fd).map_err(|_| unsupported())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(unsupported());
    }
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| unsupported())?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return Err(unsupported());
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| unsupported())?;
    if buf.len() > max_bytes {
        return Err(unsupported());
    }
    Ok(Some(buf))
}

#[cfg(not(unix))]
pub(super) fn read_optional_regular_under_dir(
    root: &std::path::Path,
    rel: &std::path::Path,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, crate::error::Rejection> {
    let path = root.join(rel);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {
            Ok(Some(read_regular_file_bounded(&path, max_bytes)?))
        }
        Ok(_) => Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unsupported()),
    }
}

#[doc(hidden)]
pub fn reject_submodules_root(worktree: &std::path::Path) -> Result<(), crate::error::Rejection> {
    if std::fs::symlink_metadata(worktree.join(".gitmodules")).is_ok() {
        return Err(unsupported());
    }
    Ok(())
}

#[doc(hidden)]
pub fn reject_gitlinks_in_listing(listing: &[u8]) -> Result<(), crate::error::Rejection> {
    for entry in listing.split(|&b| b == 0) {
        if entry.starts_with(b"160000 ") {
            return Err(unsupported());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn normalize_lexical(
    base: &std::path::Path,
    raw: &str,
) -> Result<std::path::PathBuf, crate::error::Rejection> {
    let raw_path = std::path::Path::new(raw);
    let combined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        base.join(raw_path)
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    let mut is_abs = false;
    for comp in combined.components() {
        match comp {
            std::path::Component::RootDir => {
                is_abs = true;
                parts.clear();
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop().ok_or_else(unsupported)?;
            }
            std::path::Component::Normal(name) => parts.push(name.to_os_string()),
            std::path::Component::Prefix(_) => return Err(unsupported()),
        }
    }
    if !is_abs {
        return Err(unsupported());
    }
    let mut out = std::path::PathBuf::from("/");
    for part in parts {
        out.push(part);
    }
    Ok(out)
}

#[cfg(unix)]
fn open_dir_nofollow_from_root(
    path: &std::path::Path,
) -> Result<std::os::fd::OwnedFd, crate::error::Rejection> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    if !path.is_absolute() {
        return Err(unsupported());
    }
    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut dir = openat(CWD, "/", dir_flags, Mode::empty()).map_err(|_| unsupported())?;
    for comp in path.components() {
        match comp {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => {
                dir = openat(&dir, name, dir_flags, Mode::empty()).map_err(|_| unsupported())?;
            }
            _ => return Err(unsupported()),
        }
    }
    Ok(dir)
}

#[cfg(unix)]
fn open_child_dir_nofollow(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> Result<std::os::fd::OwnedFd, crate::error::Rejection> {
    use rustix::fs::{Mode, OFlags, openat};
    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    openat(parent, name, dir_flags, Mode::empty()).map_err(|_| unsupported())
}

#[cfg(unix)]
fn read_regular_file_at(
    parent: &std::os::fd::OwnedFd,
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, crate::error::Rejection> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = openat(parent, name, flags, Mode::empty()).map_err(|_| unsupported())?;
    let stat = fstat(&fd).map_err(|_| unsupported())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(unsupported());
    }
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| unsupported())?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return Err(unsupported());
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| unsupported())?;
    if buf.len() > max_bytes {
        return Err(unsupported());
    }
    Ok(buf)
}

#[cfg(unix)]
fn same_inode(
    a: &std::os::fd::OwnedFd,
    b: &std::os::fd::OwnedFd,
) -> Result<bool, crate::error::Rejection> {
    let sa = rustix::fs::fstat(a).map_err(|_| unsupported())?;
    let sb = rustix::fs::fstat(b).map_err(|_| unsupported())?;
    Ok(sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino)
}

pub(super) fn require_real_dir(path: &std::path::Path) -> Result<(), crate::error::Rejection> {
    #[cfg(unix)]
    {
        let _ = open_dir_nofollow_from_root(path)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path).map_err(|_| unsupported())?;
        if meta.file_type().is_dir() {
            Ok(())
        } else {
            Err(unsupported())
        }
    }
}

/// Strictly validates `worktree/.git` (standalone dir or linked worktree with bidirectional `gitdir`/`commondir`
/// registration under `<common_dir>/worktrees/<name>`), opening every binding anchor (`<bound-root>/.git`,
/// `<common-dir>/worktrees`, `<common-dir>/worktrees/<name>`) with `O_NOFOLLOW | O_DIRECTORY` (never following symlinks).
#[cfg(unix)]
#[doc(hidden)]
pub fn resolve_validated_git_dirs(
    worktree: &std::path::Path,
    bound_root: Option<&std::path::Path>,
) -> Result<ValidatedGitDirs, crate::error::Rejection> {
    use rustix::fs::{AtFlags, FileType, statat};
    let wt_fd = open_dir_nofollow_from_root(worktree)?;
    let dot_git_stat =
        statat(&wt_fd, ".git", AtFlags::SYMLINK_NOFOLLOW).map_err(|_| unsupported())?;
    match FileType::from_raw_mode(dot_git_stat.st_mode) {
        FileType::Directory => {
            let git_fd = open_child_dir_nofollow(&wt_fd, std::ffi::OsStr::new(".git"))?;
            match statat(&git_fd, "commondir", AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => {}
                _ => return Err(unsupported()),
            }
            let _ = open_child_dir_nofollow(&git_fd, std::ffi::OsStr::new("objects"))?;
            let _ = open_child_dir_nofollow(&git_fd, std::ffi::OsStr::new("refs"))?;
            let _ = read_regular_file_at(&git_fd, "HEAD", MAX_GIT_META_BYTES)?;
            if let Some(bound) = bound_root {
                let bound_fd = open_dir_nofollow_from_root(bound)?;
                let bound_git_fd =
                    open_child_dir_nofollow(&bound_fd, std::ffi::OsStr::new(".git"))?;
                if !same_inode(&wt_fd, &bound_fd)? || !same_inode(&git_fd, &bound_git_fd)? {
                    return Err(unsupported());
                }
            }
            let git_dir = worktree.join(".git");
            Ok(ValidatedGitDirs {
                common_dir: git_dir.clone(),
                git_dir,
            })
        }
        FileType::RegularFile => {
            let bytes = read_regular_file_at(&wt_fd, ".git", MAX_GIT_META_BYTES)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| unsupported())?;
            let raw = text
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("gitdir:"))
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .ok_or_else(unsupported)?;
            let git_dir = normalize_lexical(worktree, raw)?;
            let git_fd = open_dir_nofollow_from_root(&git_dir)?;
            if git_dir.starts_with(worktree) {
                return Err(unsupported());
            }
            // Linked worktrees MUST carry `commondir`, live directly inside `<common_dir>/worktrees/<name>`
            // (with zero symlinked binding anchors), and carry a `gitdir` back-pointer referencing `worktree/.git`.
            let common_bytes = read_regular_file_at(&git_fd, "commondir", MAX_GIT_META_BYTES)?;
            let common_raw = std::str::from_utf8(&common_bytes)
                .map_err(|_| unsupported())?
                .trim();
            if common_raw.is_empty() {
                return Err(unsupported());
            }
            let common_dir = normalize_lexical(&git_dir, common_raw)?;
            let common_fd = open_dir_nofollow_from_root(&common_dir)?;
            if common_dir.starts_with(worktree) {
                return Err(unsupported());
            }
            let worktrees_fd =
                open_child_dir_nofollow(&common_fd, std::ffi::OsStr::new("worktrees"))?;
            let wt_name = git_dir.file_name().ok_or_else(unsupported)?;
            let registered_git_fd = open_child_dir_nofollow(&worktrees_fd, wt_name)?;
            if !same_inode(&git_fd, &registered_git_fd)? {
                return Err(unsupported());
            }
            let back_bytes = read_regular_file_at(&git_fd, "gitdir", MAX_GIT_META_BYTES)?;
            let back_raw = std::str::from_utf8(&back_bytes)
                .map_err(|_| unsupported())?
                .trim();
            if back_raw.is_empty() {
                return Err(unsupported());
            }
            let back_resolved = normalize_lexical(&git_dir, back_raw)?;
            if back_resolved.file_name() != Some(std::ffi::OsStr::new(".git")) {
                return Err(unsupported());
            }
            let back_parent = back_resolved.parent().ok_or_else(unsupported)?;
            let back_parent_fd = open_dir_nofollow_from_root(back_parent)?;
            if !same_inode(&back_parent_fd, &wt_fd)? {
                return Err(unsupported());
            }
            let _ = open_child_dir_nofollow(&common_fd, std::ffi::OsStr::new("objects"))?;
            let _ = open_child_dir_nofollow(&common_fd, std::ffi::OsStr::new("refs"))?;
            let _ = read_regular_file_at(&git_fd, "HEAD", MAX_GIT_META_BYTES)?;
            if let Some(bound) = bound_root {
                let bound_fd = open_dir_nofollow_from_root(bound)?;
                let bound_git_fd =
                    open_child_dir_nofollow(&bound_fd, std::ffi::OsStr::new(".git"))?;
                if !same_inode(&common_fd, &bound_git_fd)? {
                    return Err(unsupported());
                }
            }
            Ok(ValidatedGitDirs {
                git_dir,
                common_dir,
            })
        }
        _ => Err(unsupported()),
    }
}

#[cfg(not(unix))]
#[doc(hidden)]
pub fn resolve_validated_git_dirs(
    worktree: &std::path::Path,
    bound_root: Option<&std::path::Path>,
) -> Result<ValidatedGitDirs, crate::error::Rejection> {
    let dot_git = worktree.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).map_err(|_| unsupported())?;
    if meta.file_type().is_dir() {
        if std::fs::symlink_metadata(dot_git.join("commondir")).is_ok() {
            return Err(unsupported());
        }
        require_real_dir(&dot_git.join("objects"))?;
        require_real_dir(&dot_git.join("refs"))?;
        let _ = read_regular_file_bounded(&dot_git.join("HEAD"), MAX_GIT_META_BYTES)?;
        if let Some(bound) = bound_root
            && (worktree != bound || dot_git != bound.join(".git"))
        {
            return Err(unsupported());
        }
        return Ok(ValidatedGitDirs {
            common_dir: dot_git.clone(),
            git_dir: dot_git,
        });
    }
    Err(unsupported())
}
