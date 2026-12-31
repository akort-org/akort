use super::fence::{MAX_ADOPT_TREE_DEPTH, MAX_ADOPT_TREE_ENTRIES, MAX_GIT_META_BYTES};
#[cfg(unix)]
use super::git_dirs::open_dir_nofollow_from_root;
use super::git_dirs::{
    read_optional_regular_under_dir, read_regular_file_bounded, validate_symref_rel_path,
};
use crate::error::{invalid, unsupported};

fn hash_metadata(hasher: &mut sha2::Sha256, meta: &std::fs::Metadata) {
    use sha2::Digest;
    let kind: u8 = if meta.file_type().is_symlink() {
        1
    } else if meta.file_type().is_dir() {
        2
    } else if meta.file_type().is_file() {
        3
    } else {
        4
    };
    hasher.update([kind]);
    hasher.update(meta.len().to_le_bytes());
    if let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        hasher.update(dur.as_secs().to_le_bytes());
        hasher.update(dur.subsec_nanos().to_le_bytes());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hasher.update(meta.dev().to_le_bytes());
        hasher.update(meta.ino().to_le_bytes());
        hasher.update(meta.mode().to_le_bytes());
    }
}

/// Non-blocking, O(1) Git metadata + worktree root fingerprint verified before/after git and inside the SQLite writer tx.
#[doc(hidden)]
pub fn adopt_fence_fingerprint(
    worktree: &std::path::Path,
    git_dir: &std::path::Path,
    common_dir: &std::path::Path,
) -> Result<String, crate::error::Rejection> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-adopt-fence-v4\0");
    hasher.update(worktree.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(git_dir.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(common_dir.as_os_str().as_encoded_bytes());
    hasher.update([0]);

    let wt_meta = std::fs::symlink_metadata(worktree).map_err(|_| unsupported())?;
    if !wt_meta.file_type().is_dir() {
        return Err(unsupported());
    }
    hash_metadata(&mut hasher, &wt_meta);

    // Hash the worktree's own `.git` entry (and linked worktree pointer bytes if it is a regular file).
    let dot_git = worktree.join(".git");
    let dot_git_meta = std::fs::symlink_metadata(&dot_git).map_err(|_| unsupported())?;
    hasher.update(b"DOTGIT\0");
    hash_metadata(&mut hasher, &dot_git_meta);
    if dot_git_meta.file_type().is_file() {
        let pointer_bytes = read_regular_file_bounded(&dot_git, MAX_GIT_META_BYTES)?;
        hasher.update(b"DOTGIT_FILE\0");
        hasher.update(&pointer_bytes);
    } else if !dot_git_meta.file_type().is_dir() {
        return Err(unsupported());
    }

    // Bounded non-blocking reads of HEAD and its validated symref target, plus lstat of packed-refs and index.
    let head_bytes = read_regular_file_bounded(&git_dir.join("HEAD"), MAX_GIT_META_BYTES)?;
    hasher.update(b"HEAD\0");
    hasher.update(&head_bytes);
    if let Ok(head_str) = std::str::from_utf8(&head_bytes)
        && let Some(symref) = head_str.trim().strip_prefix("ref:")
    {
        let rel = validate_symref_rel_path(symref.trim())?;
        if let Some(ref_bytes) =
            read_optional_regular_under_dir(common_dir, rel, MAX_GIT_META_BYTES)?
        {
            hasher.update(b"SYMREF\0");
            hasher.update(&ref_bytes);
        }
    }
    match std::fs::symlink_metadata(common_dir.join("packed-refs")) {
        Ok(packed_meta) if packed_meta.file_type().is_file() => {
            hasher.update(b"PACKED\0");
            hash_metadata(&mut hasher, &packed_meta);
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }
    match std::fs::symlink_metadata(git_dir.join("index")) {
        Ok(index_meta) if index_meta.file_type().is_file() => {
            hasher.update(b"INDEX\0");
            hash_metadata(&mut hasher, &index_meta);
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }
    Ok(hex::encode(hasher.finalize()))
}

#[doc(hidden)]
pub fn worktree_tree_fingerprint(
    worktree: &std::path::Path,
) -> Result<String, crate::error::Rejection> {
    let mut visited = 0usize;
    worktree_tree_fingerprint_with_cap(worktree, MAX_ADOPT_TREE_ENTRIES, &mut visited)
}

#[cfg(unix)]
fn walk_tree_fingerprint_dir(
    dir_fd: std::os::fd::OwnedFd,
    prefix: &std::path::Path,
    depth: usize,
    max_entries: usize,
    visited: &mut usize,
    hasher: &mut sha2::Sha256,
) -> Result<(), crate::error::Rejection> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
    use sha2::Digest;
    use std::os::unix::ffi::OsStrExt;

    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut names: Vec<std::ffi::CString> = Vec::new();
    {
        for entry in rustix::fs::Dir::read_from(&dir_fd).map_err(|_| unsupported())? {
            let entry = entry.map_err(|_| unsupported())?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            if prefix.as_os_str().is_empty() && name == c".git" {
                continue;
            }
            *visited += 1;
            if *visited > max_entries {
                return Err(invalid());
            }
            names.push(name.to_owned());
        }
    }
    names.sort();
    // `Dir` handle is dropped before recursing; at most one FD per depth level (`O(depth <= 32)`).
    for name in names {
        let rel = prefix.join(std::ffi::OsStr::from_bytes(name.as_bytes()));
        let stat = statat(&dir_fd, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| unsupported())?;
        hasher.update(b"E\0");
        hasher.update(rel.as_os_str().as_encoded_bytes());
        hasher.update([0]);
        hasher.update(stat.st_mode.to_le_bytes());
        hasher.update(stat.st_size.to_le_bytes());
        hasher.update(stat.st_mtime.to_le_bytes());
        hasher.update(stat.st_mtime_nsec.to_le_bytes());
        hasher.update(stat.st_ctime.to_le_bytes());
        hasher.update(stat.st_ctime_nsec.to_le_bytes());
        hasher.update(stat.st_dev.to_le_bytes());
        hasher.update(stat.st_ino.to_le_bytes());
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            if depth + 1 > MAX_ADOPT_TREE_DEPTH {
                return Err(invalid());
            }
            let child_fd = openat(&dir_fd, name.as_c_str(), dir_flags, Mode::empty())
                .map_err(|_| unsupported())?;
            walk_tree_fingerprint_dir(child_fd, &rel, depth + 1, max_entries, visited, hasher)?;
        }
    }
    Ok(())
}

/// Off-lock `O_NOFOLLOW | O_DIRECTORY | O_NONBLOCK` metadata-only worktree tree fingerprint.
/// Aborts immediately during `read_dir` enumeration BEFORE pushing or sorting once `max_entries` is exceeded.
/// Keeps at most `O(depth <= 32)` open FDs, never opens regular files or FIFOs, and never runs inside the SQLite writer tx.
#[cfg(unix)]
pub(super) fn worktree_tree_fingerprint_with_cap(
    worktree: &std::path::Path,
    max_entries: usize,
    visited_out: &mut usize,
) -> Result<String, crate::error::Rejection> {
    use sha2::Digest;

    let root_fd = open_dir_nofollow_from_root(worktree)?;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-adopt-tree-v2\0");
    walk_tree_fingerprint_dir(
        root_fd,
        std::path::Path::new(""),
        0,
        max_entries,
        visited_out,
        &mut hasher,
    )?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(not(unix))]
pub(super) fn worktree_tree_fingerprint_with_cap(
    worktree: &std::path::Path,
    max_entries: usize,
    visited_out: &mut usize,
) -> Result<String, crate::error::Rejection> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-adopt-tree-v2\0");
    let mut stack = vec![(worktree.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let mut entries: Vec<(std::ffi::OsString, std::path::PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(|_| unsupported())? {
            let entry = entry.map_err(|_| unsupported())?;
            let name = entry.file_name();
            if dir == worktree && name == ".git" {
                continue;
            }
            visited += 1;
            *visited_out = visited;
            if visited > max_entries {
                return Err(invalid());
            }
            entries.push((name, entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, path) in entries {
            let rel = path.strip_prefix(worktree).map_err(|_| unsupported())?;
            let meta = std::fs::symlink_metadata(&path).map_err(|_| unsupported())?;
            hasher.update(b"E\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update([0]);
            hash_metadata(&mut hasher, &meta);
            if meta.file_type().is_dir() {
                if depth + 1 > MAX_ADOPT_TREE_DEPTH {
                    return Err(invalid());
                }
                stack.push((path, depth + 1));
            }
        }
    }
    Ok(hex::encode(hasher.finalize()))
}
