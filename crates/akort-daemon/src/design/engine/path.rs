// SPDX-License-Identifier: AGPL-3.0-only
//! F192/F237: read a design artifact from inside a root on the serving host.
//!
//! [`read_artifact`] is the only way to get artifact bytes; there is deliberately no API that returns a
//! path, because a validated path can be swapped (symlink, FIFO) before it is opened. Instead the root is
//! opened as a directory fd and every component is opened relative to its parent with `O_NOFOLLOW`.

use std::path::Path;

use super::MAX_ARTIFACT_BYTES;

const NATIVE_SUFFIX: &str = ".akort.design.json";
const MAX_RELATIVE_BYTES: usize = 1024;

/// Why an artifact reference was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactPathError {
    #[error("empty artifact path")]
    Empty,
    #[error("artifact path is too long")]
    TooLong,
    #[error("artifact path contains NUL")]
    Nul,
    #[error("artifact path contains a backslash")]
    Backslash,
    #[error("artifact path is absolute")]
    Absolute,
    #[error("artifact path contains `..`")]
    Traversal,
    #[error("artifact path has an empty or `.` segment")]
    BadSegment,
    #[error("artifact path must end with .akort.design.json")]
    WrongExtension,
    #[error("artifact path crosses a symlink")]
    Symlink,
    #[error("artifact not found")]
    NotFound,
    #[error("artifact is not a regular file")]
    NotFile,
    #[error("artifact exceeds the byte limit")]
    TooLarge,
    #[error("artifact reads are unsupported on this platform")]
    Unsupported,
    #[error("artifact io error: {0}")]
    Io(String),
}

#[cfg(unix)]
fn io(error: &std::io::Error) -> ArtifactPathError {
    if error.kind() == std::io::ErrorKind::NotFound {
        return ArtifactPathError::NotFound;
    }
    if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
        return ArtifactPathError::Symlink;
    }
    ArtifactPathError::Io(error.kind().to_string())
}

/// Lexical checks: rejects empty or overlong paths, NUL, backslashes, absolute paths, `..`, empty or
/// `.` segments, and a final name not ending `.akort.design.json`. Returns the segments.
fn validate_relative(relative: &str) -> Result<Vec<&str>, ArtifactPathError> {
    if relative.is_empty() {
        return Err(ArtifactPathError::Empty);
    }
    if relative.len() > MAX_RELATIVE_BYTES {
        return Err(ArtifactPathError::TooLong);
    }
    if relative.contains('\0') {
        return Err(ArtifactPathError::Nul);
    }
    if relative.contains('\\') {
        return Err(ArtifactPathError::Backslash);
    }
    if relative.starts_with('/') || Path::new(relative).is_absolute() {
        return Err(ArtifactPathError::Absolute);
    }
    let segments: Vec<&str> = relative.split('/').collect();
    for segment in &segments {
        match *segment {
            ".." => return Err(ArtifactPathError::Traversal),
            "" | "." => return Err(ArtifactPathError::BadSegment),
            _ => {}
        }
    }
    let name = segments.last().copied().unwrap_or_default();
    if name.len() <= NATIVE_SUFFIX.len() || !name.ends_with(NATIVE_SUFFIX) {
        return Err(ArtifactPathError::WrongExtension);
    }
    Ok(segments)
}

/// Reads an artifact under `root` on the serving host. After the lexical checks, the root is opened as a
/// directory fd and each segment is opened relative to its parent with `O_NOFOLLOW` (intermediates also
/// `O_DIRECTORY`), so a symlink anywhere fails with [`ArtifactPathError::Symlink`] even if it appears
/// after validation. The final file is opened `O_NONBLOCK` and `fstat`ed: a FIFO, device or directory is
/// [`ArtifactPathError::NotFile`] without blocking. Reads stop at `MAX_ARTIFACT_BYTES`. The bytes are
/// what [`super::artifact_sha256`] digests. Fails closed with `Unsupported` off unix.
pub fn read_artifact(root: &Path, relative: &str) -> Result<Vec<u8>, ArtifactPathError> {
    read_artifact_with_hook(root, relative, || {})
}

/// [`read_artifact`] with `hook` run after the root fd is open and before the walk, so tests can swap
/// components deterministically mid-read. Not for production callers.
#[doc(hidden)]
pub fn read_artifact_with_hook(
    root: &Path,
    relative: &str,
    hook: impl FnOnce(),
) -> Result<Vec<u8>, ArtifactPathError> {
    let segments = validate_relative(relative)?;
    #[cfg(unix)]
    {
        read_beneath(root, &segments, hook)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, segments, hook);
        Err(ArtifactPathError::Unsupported)
    }
}

#[cfg(unix)]
fn read_beneath(
    root: &Path,
    segments: &[&str],
    hook: impl FnOnce(),
) -> Result<Vec<u8>, ArtifactPathError> {
    use std::io::Read;

    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, open, openat, statat};

    let errno = |e: rustix::io::Errno| io(&e.into());
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut dir = open(root, dir_flags, Mode::empty()).map_err(errno)?;
    hook();
    let (name, parents) = segments.split_last().ok_or(ArtifactPathError::Empty)?;
    for segment in parents {
        let next = openat(&dir, *segment, dir_flags | OFlags::NOFOLLOW, Mode::empty());
        dir = match next {
            Ok(fd) => fd,
            // Classification only: the open already refused to traverse this entry.
            Err(rustix::io::Errno::NOTDIR) => {
                return Err(match statat(&dir, *segment, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(s) if FileType::from_raw_mode(s.st_mode) == FileType::Symlink => {
                        ArtifactPathError::Symlink
                    }
                    _ => ArtifactPathError::NotFound,
                });
            }
            Err(e) => return Err(errno(e)),
        };
    }
    let file_flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = openat(&dir, *name, file_flags, Mode::empty()).map_err(errno)?;
    let stat = fstat(&fd).map_err(errno)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(ArtifactPathError::NotFile);
    }
    if u64::try_from(stat.st_size).unwrap_or(u64::MAX) > MAX_ARTIFACT_BYTES as u64 {
        return Err(ArtifactPathError::TooLarge);
    }
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_ARTIFACT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io(&e))?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(ArtifactPathError::TooLarge);
    }
    Ok(bytes)
}
