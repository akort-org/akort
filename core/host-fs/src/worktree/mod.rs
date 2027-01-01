// SPDX-License-Identifier: AGPL-3.0-only

//! Linked git worktree detection and ephemeral worktree workspace path resolution.

mod ephemeral;
mod fs;
#[cfg(windows)]
mod fs_win;
mod hosting;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_ephemeral;
#[cfg(test)]
mod tests_git;
#[cfg(test)]
mod tests_hosting;
#[cfg(test)]
mod tests_scratch;

use std::ffi::OsStr;
use std::path::Path;

use self::fs::{DirHandle, DotGitKind, StartDir, canonical_or_norm, opt_open};
use crate::discovery::normalize_workspace_key;

pub use self::ephemeral::{
    collect_known_workspace_roots, deterministic_cwd_project_key, is_agent_scratch_spelling,
    is_agent_scratch_workspace, is_ephemeral_worktree_path, resolve_workspace_path,
    workspace_basename,
};
pub use self::hosting::{Hosting, worktree_hosting};

const MAX_GIT_META_BYTES: usize = 8 * 1024;
const MAX_GIT_CONFIG_BYTES: usize = 256 * 1024;
const MAX_ANCESTOR_LEVELS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeIoError {
    UnsafeSymlink,
    NotRegularFile,
    InvalidMetadata,
    DepthLimitExceeded,
    Io,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitCheckoutKind {
    None,
    /// Independent standalone repository (`.git` dir, `--separate-git-dir` main checkout, or submodule).
    Standalone,
    /// Verified linked git worktree with optional non-bare main repository working tree root.
    LinkedWorktree {
        main_repo_root: Option<String>,
    },
    /// `.git` file pointing to a missing `<...>/.git/worktrees/<name>` admin directory.
    DanglingLinkedWorktree,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedWorkspace {
    Canonical(String),
    /// Verified linked worktree with no provable parent checkout or dangling linked worktree.
    LinkedWithoutParent,
    /// Deleted ephemeral worktree path that could not be uniquely resolved to a credible parent repo.
    UnresolvedEphemeral,
    /// Agent scratch directory that must never resolve as a workspace.
    AgentScratch,
    /// Filesystem inspection failed due to an unsafe symlink, non-regular file, depth overflow, or I/O/metadata error.
    InspectionError(WorktreeIoError),
}

fn parse_git_file_target_str(content: &str) -> Result<&str, WorktreeIoError> {
    let raw = content
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("gitdir:"))
        .ok_or(WorktreeIoError::InvalidMetadata)?
        .trim();
    let target = akort_proto::strip_windows_verbatim_drive(raw);
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err(WorktreeIoError::InvalidMetadata);
    }
    Ok(target)
}

fn is_dangling_worktree_target(target: &str) -> bool {
    let segs: Vec<&str> = target
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    let n = segs.len();
    n >= 3
        && segs[n - 3] == ".git"
        && segs[n - 2] == "worktrees"
        && !matches!(segs[n - 1], "." | "..")
        && !segs[..n - 2].contains(&"modules")
}

fn parse_gitdir_backlink_parent(raw: &str) -> Option<&str> {
    let trimmed = akort_proto::strip_windows_verbatim_drive(raw.trim());
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.ends_with(['/', '\\'])
    {
        return None;
    }
    let Some(idx) = trimmed.rfind(['/', '\\']) else {
        return (trimmed == ".git").then_some(".");
    };
    if &trimmed[idx + 1..] != ".git" {
        return None;
    }
    let parent = &trimmed[..idx];
    if parent.is_empty() {
        return Some("/");
    }
    let b = parent.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Some(&trimmed[..idx + 1]);
    }
    Some(parent)
}

fn strip_ini_comment(line: &str) -> &str {
    let (mut quoted, mut esc) = (false, false);
    for (i, ch) in line.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '\\' if quoted => esc = true,
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

fn is_bare_git_config(config: &str) -> bool {
    let (mut in_core, mut bare) = (false, false);
    for raw in config.strip_prefix('\u{feff}').unwrap_or(config).lines() {
        let mut line = strip_ini_comment(raw).trim();
        if let Some(rest) = line.strip_prefix('[') {
            let Some(end) = rest.find(']') else {
                continue;
            };
            in_core = rest[..end].trim().eq_ignore_ascii_case("core");
            line = rest[end + 1..].trim();
        }
        if !in_core || line.is_empty() {
            continue;
        }
        let (key, val) = line
            .split_once('=')
            .map_or((line, None), |(k, v)| (k.trim(), Some(v)));
        if !key.eq_ignore_ascii_case("bare") {
            continue;
        }
        let Some(raw_val) = val else {
            bare = true;
            continue;
        };
        let (mut unq, mut quoted, mut esc) = (String::with_capacity(raw_val.len()), false, false);
        for ch in raw_val.trim().chars() {
            match ch {
                _ if esc => {
                    unq.push(ch);
                    esc = false;
                }
                '\\' if quoted => esc = true,
                '"' => quoted = !quoted,
                _ => unq.push(ch),
            }
        }
        match unq.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" => bare = true,
            "" | "false" | "no" | "off" => bare = false,
            other => {
                if let Ok(n) = other.parse::<i64>() {
                    bare = n != 0;
                }
            }
        }
    }
    bare
}

fn inspect_dot_git_at(
    ancestor: &DirHandle,
    is_direct: bool,
) -> Result<GitCheckoutKind, WorktreeIoError> {
    match ancestor.stat_dot_git()? {
        DotGitKind::Missing => return Ok(GitCheckoutKind::None),
        DotGitKind::Directory => return Ok(GitCheckoutKind::Standalone),
        DotGitKind::RegularFile => {}
    }
    let content = ancestor
        .read_regular_file(".git", MAX_GIT_META_BYTES)?
        .ok_or(WorktreeIoError::Io)?;
    let target = parse_git_file_target_str(&content)?;
    let Some(git_dir) = opt_open(ancestor.open_relative_dir(target))? else {
        return Ok(if is_dangling_worktree_target(target) {
            GitCheckoutKind::DanglingLinkedWorktree
        } else if is_direct {
            GitCheckoutKind::Standalone
        } else {
            GitCheckoutKind::None
        });
    };
    let Some(common_raw) = git_dir.read_regular_file("commondir", MAX_GIT_META_BYTES)? else {
        return Ok(GitCheckoutKind::Standalone);
    };
    let Some(common_dir) = opt_open(git_dir.open_relative_dir(common_raw.trim()))? else {
        return Ok(GitCheckoutKind::Standalone);
    };
    let Some(wt_name) = git_dir.real_path.file_name() else {
        return Ok(GitCheckoutKind::Standalone);
    };
    let Some(wt_parent) = opt_open(common_dir.open_child_dir(OsStr::new("worktrees")))? else {
        return Ok(GitCheckoutKind::Standalone);
    };
    let Some(registered) = opt_open(wt_parent.open_child_dir(wt_name))? else {
        return Ok(GitCheckoutKind::Standalone);
    };
    if !git_dir.same_dir(&registered)? {
        return Ok(GitCheckoutKind::Standalone);
    }
    let Some(back_raw) = git_dir.read_regular_file("gitdir", MAX_GIT_META_BYTES)? else {
        return Ok(GitCheckoutKind::Standalone);
    };
    let Some(back_str) = parse_gitdir_backlink_parent(&back_raw) else {
        return Ok(GitCheckoutKind::Standalone);
    };
    let Some(back_parent) = opt_open(git_dir.open_relative_dir(back_str))? else {
        return Ok(GitCheckoutKind::Standalone);
    };
    if !back_parent.same_dir(ancestor)? {
        return Ok(GitCheckoutKind::Standalone);
    }
    let is_dot_git = common_dir.real_path.file_name() == Some(OsStr::new(".git"));
    let is_bare = is_dot_git
        && common_dir
            .read_regular_file("config", MAX_GIT_CONFIG_BYTES)?
            .as_deref()
            .is_some_and(is_bare_git_config);
    let main_repo_root = if is_dot_git
        && !is_bare
        && let Some(main_root) = common_dir.real_path.parent()
        && let Some(main_dir) = opt_open(DirHandle::open_from_root(main_root))?
        && !main_dir.same_dir(ancestor)?
    {
        Some(canonical_or_norm(main_root))
    } else {
        None
    };
    Ok(GitCheckoutKind::LinkedWorktree { main_repo_root })
}

fn step_crossed_ephemeral(seg: Option<&OsStr>, crossed: &mut bool, prev_was_worktrees: &mut bool) {
    *crossed |= seg == Some(OsStr::new(".worktrees"))
        || (*prev_was_worktrees
            && matches!(
                seg.and_then(OsStr::to_str),
                Some(".claude" | ".t3" | ".codex")
            ));
    *prev_was_worktrees = seg == Some(OsStr::new("worktrees"));
}

fn inspect_git_checkout_inner(
    path: &Path,
    max_levels: usize,
) -> Result<GitCheckoutKind, WorktreeIoError> {
    let Some(norm) = path.to_str().and_then(normalize_workspace_key) else {
        return Err(WorktreeIoError::InvalidMetadata);
    };
    let host_path = Path::new(&norm);
    if !host_path.is_absolute() {
        return Ok(GitCheckoutKind::None);
    }
    let (mut anc, mut start) = (host_path, None);
    let (mut crossed_ephemeral, mut prev_was_worktrees) = (false, false);
    for step in 0..=max_levels {
        match DirHandle::open_start(anc)? {
            StartDir::Dir(dir) => {
                start = Some((dir, step));
                break;
            }
            StartDir::NotDir => return Ok(GitCheckoutKind::None),
            StartDir::Missing => {}
        }
        if step == max_levels {
            if max_levels > 0 && anc.parent().is_some_and(|p| p != anc) {
                return Err(WorktreeIoError::DepthLimitExceeded);
            }
            return Ok(GitCheckoutKind::None);
        }
        step_crossed_ephemeral(
            anc.file_name(),
            &mut crossed_ephemeral,
            &mut prev_was_worktrees,
        );
        let Some(p) = anc.parent().filter(|p| *p != anc) else {
            return Ok(GitCheckoutKind::None);
        };
        anc = p;
    }
    let Some((mut cur, levels_walked)) = start else {
        return Ok(GitCheckoutKind::None);
    };
    for level in levels_walked..=max_levels {
        match inspect_dot_git_at(&cur, level == 0)? {
            GitCheckoutKind::None => {}
            found @ (GitCheckoutKind::LinkedWorktree { .. }
            | GitCheckoutKind::DanglingLinkedWorktree) => return Ok(found),
            GitCheckoutKind::Standalone => {
                return Ok(if !crossed_ephemeral {
                    GitCheckoutKind::Standalone
                } else {
                    GitCheckoutKind::None
                });
            }
        }
        if level == max_levels {
            if max_levels > 0 && cur.parent()?.is_some() {
                return Err(WorktreeIoError::DepthLimitExceeded);
            }
            return Ok(GitCheckoutKind::None);
        }
        step_crossed_ephemeral(
            cur.real_path.file_name(),
            &mut crossed_ephemeral,
            &mut prev_was_worktrees,
        );
        let Some(parent) = cur.parent()? else {
            return Ok(GitCheckoutKind::None);
        };
        cur = parent;
    }
    Ok(GitCheckoutKind::None)
}

pub fn inspect_git_checkout(path: &Path) -> Result<GitCheckoutKind, WorktreeIoError> {
    inspect_git_checkout_inner(path, MAX_ANCESTOR_LEVELS)
}

pub fn inspect_git_checkout_direct(path: &Path) -> Result<GitCheckoutKind, WorktreeIoError> {
    inspect_git_checkout_inner(path, 0)
}

/// What a path holds, compared with a folder while both are open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderAt {
    Same,
    /// Another folder, something that is no folder, or a link, even one that leads to the same folder.
    Another,
    Gone,
    Unreadable(WorktreeIoError),
}

/// Compares what is at `path` with `folder`; an error if `folder` itself cannot be opened.
pub fn folder_at(path: &Path, folder: &Path) -> Result<FolderAt, WorktreeIoError> {
    let folder = opt_open(DirHandle::open_from_root(folder))?.ok_or(WorktreeIoError::Io)?;
    let found = match opt_open(DirHandle::open_from_root(path)) {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(FolderAt::Gone),
        Err(WorktreeIoError::UnsafeSymlink | WorktreeIoError::InvalidMetadata) => {
            return Ok(FolderAt::Another);
        }
        Err(error) => return Ok(FolderAt::Unreadable(error)),
    };
    Ok(match found.same_dir(&folder) {
        Ok(true) => FolderAt::Same,
        Ok(false) => FolderAt::Another,
        Err(error) => FolderAt::Unreadable(error),
    })
}

pub fn is_linked_git_worktree_dir(path: &Path) -> bool {
    matches!(
        inspect_git_checkout_direct(path),
        Ok(GitCheckoutKind::LinkedWorktree { .. } | GitCheckoutKind::DanglingLinkedWorktree)
    )
}

pub fn is_standalone_git_repo_dir(path: &Path) -> bool {
    matches!(
        inspect_git_checkout_direct(path),
        Ok(GitCheckoutKind::Standalone)
    )
}
