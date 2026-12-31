// SPDX-License-Identifier: AGPL-3.0-only

//! Whether new worktrees can be made for a folder, by the rule the daemon applies to isolated missions.

use std::ffi::OsStr;
use std::path::Path;

use super::fs::{DirHandle, DotGitKind, opt_open};
use super::{MAX_ANCESTOR_LEVELS, MAX_GIT_META_BYTES, WorktreeIoError};

const MAX_PACKED_REFS_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hosting {
    Works,
    NoRepository,
    /// `.git` is a file: a linked worktree or a submodule.
    GitFile,
    /// `.git` is a symbolic link.
    GitLink,
    /// The branch in `HEAD` has no commit yet.
    NoCommit,
    /// The folder could not be read, or its repository stores refs in another way.
    Unknown,
}

/// Reads the disk; never call it on a thread that draws.
pub fn worktree_hosting(path: &Path) -> Hosting {
    inspect(path).unwrap_or(Hosting::Unknown)
}

fn inspect(path: &Path) -> Result<Hosting, WorktreeIoError> {
    let real = std::fs::canonicalize(path).map_err(|_| WorktreeIoError::Io)?;
    let mut dir = opt_open(DirHandle::open_from_root(&real))?.ok_or(WorktreeIoError::Io)?;
    for _ in 0..=MAX_ANCESTOR_LEVELS {
        match dir.stat_dot_git() {
            Ok(DotGitKind::Missing) => {}
            Ok(DotGitKind::RegularFile) => return Ok(Hosting::GitFile),
            Ok(DotGitKind::Directory) => {
                let git = opt_open(dir.open_child_dir(OsStr::new(".git")))?;
                let git = git.ok_or(WorktreeIoError::Io)?;
                if let Some(head) = repository_head(&git)? {
                    return commit_state(&git, &head);
                }
            }
            Err(WorktreeIoError::UnsafeSymlink) => return Ok(Hosting::GitLink),
            Err(error) => return Err(error),
        }
        match dir.parent()? {
            Some(parent) => dir = parent,
            None => return Ok(Hosting::NoRepository),
        }
    }
    Err(WorktreeIoError::DepthLimitExceeded)
}

/// `None` when git would not take `git` for a repository and look further up.
fn repository_head(git: &DirHandle) -> Result<Option<String>, WorktreeIoError> {
    let Some(head) = git.read_regular_file("HEAD", MAX_GIT_META_BYTES)? else {
        return Ok(None);
    };
    for part in ["objects", "refs"] {
        if opt_open(git.open_child_dir(OsStr::new(part)))?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(head))
}

fn commit_state(git: &DirHandle, head: &str) -> Result<Hosting, WorktreeIoError> {
    let head = head.trim();
    if is_hash(head) {
        return Ok(Hosting::Works);
    }
    let Some(name) = head.strip_prefix("ref:").map(str::trim) else {
        return Ok(Hosting::Unknown);
    };
    // Reftable repositories keep `ref: refs/heads/.invalid` here.
    let is_plain = name.split('/').all(|part| {
        !part.is_empty() && !part.starts_with('.') && !part.chars().any(char::is_control)
    });
    if !is_plain || opt_open(git.open_child_dir(OsStr::new("reftable")))?.is_some() {
        return Ok(Hosting::Unknown);
    }
    let Some((folder, file)) = name.rsplit_once('/').filter(|_| name.starts_with("refs/")) else {
        return Ok(Hosting::Unknown);
    };
    if let Some(dir) = opt_open(git.open_relative_dir(folder))? {
        match dir.read_regular_file(file, MAX_GIT_META_BYTES) {
            Ok(Some(target)) if is_hash(target.trim()) => return Ok(Hosting::Works),
            Ok(Some(_)) => return Ok(Hosting::Unknown),
            // An empty folder can stay behind where branches below this name were.
            Ok(None) | Err(WorktreeIoError::NotRegularFile) => {}
            Err(error) => return Err(error),
        }
    }
    let packed = git.read_regular_file("packed-refs", MAX_PACKED_REFS_BYTES)?;
    let is_packed = packed.is_some_and(|packed| {
        packed
            .lines()
            .filter_map(|line| line.trim_end().split_once(' '))
            .any(|(hash, packed)| packed == name && is_hash(hash))
    });
    Ok(if is_packed {
        Hosting::Works
    } else {
        Hosting::NoCommit
    })
}

fn is_hash(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}
