use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::error::DaemonError;

/// Why a path failed containment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uncontained {
    Invalid,
    Missing,
}

/// Strips the Windows verbatim `\\?\` prefix from standard drive-letter paths (`\\?\X:\...` -> `X:\...`).
pub fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    let bytes = s.as_bytes();
    if bytes.len() >= 7
        && s.starts_with(r"\\?\")
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && bytes[6] == b'\\'
    {
        return PathBuf::from(&s[4..]);
    }
    path.to_path_buf()
}

/// The one containment rule for a source or bound repo root: absolute, no `.`/`..`, already canonical (no
/// symlinked component), existing, and disjoint from the daemon state dir.
pub fn contained_path(given: &Path, state_dir: &Path) -> Result<PathBuf, Uncontained> {
    if given.as_os_str().is_empty()
        || !given.is_absolute()
        || given
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(Uncontained::Invalid);
    }
    let canonical = match fs::canonicalize(given) {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(Uncontained::Missing),
        Err(_) => return Err(Uncontained::Invalid),
    };
    let canon_norm = strip_windows_verbatim(&canonical);
    let given_norm = strip_windows_verbatim(given);
    if canon_norm != given_norm {
        return Err(Uncontained::Invalid);
    }
    let state = fs::canonicalize(state_dir).map_err(|_| Uncontained::Invalid)?;
    let state_norm = strip_windows_verbatim(&state);
    if canon_norm.starts_with(&state_norm) || state_norm.starts_with(&canon_norm) {
        return Err(Uncontained::Invalid);
    }
    if cfg!(windows) && given_norm == given {
        Ok(canon_norm)
    } else {
        Ok(canonical)
    }
}

/// [`contained_path`] that is also a real directory (no `.git` required).
pub fn contained_dir(given: &Path, state_dir: &Path) -> Result<PathBuf, Uncontained> {
    let root = contained_path(given, state_dir)?;
    if !fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir()) {
        return Err(Uncontained::Invalid);
    }
    Ok(root)
}

/// [`contained_path`] that is also a git work tree root.
pub fn contained_repo(given: &Path, state_dir: &Path) -> Result<PathBuf, Uncontained> {
    let root = contained_dir(given, state_dir)?;
    if fs::symlink_metadata(root.join(".git")).is_err() {
        return Err(Uncontained::Invalid);
    }
    Ok(root)
}

/// Bytes an unprivileged process may still write on `dir`'s filesystem.
#[doc(hidden)]
pub fn free_bytes(dir: &Path) -> Result<u64, DaemonError> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(dir).map_err(std::io::Error::from)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err(DaemonError::Unsupported(
            "the free-space statvfs check requires Unix".into(),
        ))
    }
}

/// Canonical repository-relative path; rejects absolute, parent-escaping or empty paths.
pub fn canonical_path(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether a Windows `(volume serial, legacy file index)` pair can identify a file: ReFS and some network
/// filesystems report 0 or `u64::MAX` when no unique 64-bit ID exists, and such a pair proves nothing.
#[cfg(any(windows, test, feature = "test-support"))]
#[doc(hidden)]
pub fn is_unique_file_id(serial: u64, index: u64) -> bool {
    serial != 0 && index != 0 && index != u64::MAX
}

/// Atomically writes `bytes` to `target` via sibling temp file + `fsync` + `rename` + parent dir `fsync`.
#[doc(hidden)]
pub fn atomic_write_secure_file(target: &Path, bytes: &[u8]) -> Result<(), DaemonError> {
    use std::io::Write;
    let parent = target
        .parent()
        .ok_or_else(|| DaemonError::Invalid("target path has no parent directory".into()))?;
    ensure_secure_dir(parent)?;
    reject_if_symlink(target)?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| DaemonError::Invalid("target path has invalid file name".into()))?;
    let tmp = parent.join(format!(".{file_name}.tmp.{}", uuid::Uuid::now_v7()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let write_res: Result<(), DaemonError> = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    fsync_dir(parent)?;
    Ok(())
}

#[doc(hidden)]
pub fn ensure_secure_dir(path: &Path) -> Result<(), DaemonError> {
    let created = if path.exists() {
        reject_if_symlink(path)?;
        false
    } else {
        std::fs::create_dir_all(path)?;
        true
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    if created && let Some(parent) = path.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

#[doc(hidden)]
pub fn reject_if_symlink(path: &Path) -> Result<(), DaemonError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(DaemonError::QuarantineRejected(format!(
            "refusing symlink in updater state path: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[doc(hidden)]
pub fn fsync_dir(dir: &Path) -> Result<(), DaemonError> {
    #[cfg(unix)]
    {
        let handle = std::fs::File::open(dir)?;
        handle.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}
