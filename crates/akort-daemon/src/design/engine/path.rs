// SPDX-License-Identifier: AGPL-3.0-only
//! F192: resolve a design artifact reference to a regular file inside a root, on the serving host.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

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
    #[error("artifact resolves outside the root")]
    OutsideRoot,
    #[error("artifact not found")]
    NotFound,
    #[error("artifact is not a regular file")]
    NotFile,
    #[error("artifact exceeds the byte limit")]
    TooLarge,
    #[error("artifact io error: {0}")]
    Io(String),
}

fn io(error: &std::io::Error) -> ArtifactPathError {
    if error.kind() == std::io::ErrorKind::NotFound {
        return ArtifactPathError::NotFound;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
        return ArtifactPathError::Symlink;
    }
    ArtifactPathError::Io(error.kind().to_string())
}

/// Resolves `relative` under `root` to a canonical path. Rejects absolute paths, `..`, NUL, backslashes,
/// empty segments, a name not ending `.akort.design.json`, any symlink component (each is checked with
/// `symlink_metadata`), anything but a regular final file, and a canonical result outside `root`.
pub fn resolve_artifact_path(root: &Path, relative: &str) -> Result<PathBuf, ArtifactPathError> {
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

    let canonical_root = root.canonicalize().map_err(|e| io(&e))?;
    let mut current = canonical_root.clone();
    for (index, segment) in segments.iter().enumerate() {
        current.push(segment);
        let meta = std::fs::symlink_metadata(&current).map_err(|e| io(&e))?;
        if meta.file_type().is_symlink() {
            return Err(ArtifactPathError::Symlink);
        }
        let last = index + 1 == segments.len();
        if last && !meta.is_file() {
            return Err(ArtifactPathError::NotFile);
        }
        if !last && !meta.is_dir() {
            return Err(ArtifactPathError::NotFound);
        }
    }
    let resolved = current.canonicalize().map_err(|e| io(&e))?;
    if !resolved.starts_with(&canonical_root) {
        return Err(ArtifactPathError::OutsideRoot);
    }
    Ok(resolved)
}

fn open_nofollow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    options.open(path)
}

/// Resolves and reads an artifact on the serving host, refusing a final-component symlink at open time
/// (`O_NOFOLLOW`) and anything over `MAX_ARTIFACT_BYTES`. The bytes are what [`super::artifact_sha256`] digests.
pub fn read_artifact(root: &Path, relative: &str) -> Result<Vec<u8>, ArtifactPathError> {
    let path = resolve_artifact_path(root, relative)?;
    let file = open_nofollow(&path).map_err(|e| io(&e))?;
    let meta = file.metadata().map_err(|e| io(&e))?;
    if !meta.is_file() {
        return Err(ArtifactPathError::NotFile);
    }
    if meta.len() > MAX_ARTIFACT_BYTES as u64 {
        return Err(ArtifactPathError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_ARTIFACT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io(&e))?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(ArtifactPathError::TooLarge);
    }
    Ok(bytes)
}
