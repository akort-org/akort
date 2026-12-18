// SPDX-License-Identifier: AGPL-3.0-only
//! F192/F237: read a design artifact from inside a root on the serving host.
//!
//! [`read_artifact`] is the only way to get artifact bytes; there is deliberately no API that returns a
//! path, because a validated path can be swapped (symlink, FIFO) before it is opened. Instead the root is
//! opened as a directory fd and every component is opened relative to its parent with `O_NOFOLLOW`
//! (Windows: each component is opened as a reparse point and its handle held until the read is done).

use std::path::{Component, Path};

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

#[cfg(windows)]
fn io(error: &std::io::Error) -> ArtifactPathError {
    use windows_sys::Win32::Foundation::{ERROR_DIRECTORY, ERROR_PATH_NOT_FOUND};

    let not_found = [ERROR_PATH_NOT_FOUND as i32, ERROR_DIRECTORY as i32];
    if error.kind() == std::io::ErrorKind::NotFound
        || error
            .raw_os_error()
            .is_some_and(|code| not_found.contains(&code))
    {
        return ArtifactPathError::NotFound;
    }
    ArtifactPathError::Io(error.kind().to_string())
}

/// Lexical checks: rejects empty or overlong paths, NUL, backslashes, absolute paths, `..`, empty, `.`
/// or `:` segments (Windows drive-relative names and NTFS streams), segments that are not exactly one
/// normal path component, and a final name not ending `.akort.design.json`. Returns the segments.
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
            segment if segment.contains(':') => return Err(ArtifactPathError::BadSegment),
            segment => {
                let mut components = Path::new(segment).components();
                if !matches!(
                    (components.next(), components.next()),
                    (Some(Component::Normal(_)), None)
                ) {
                    return Err(ArtifactPathError::BadSegment);
                }
            }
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
/// [`ArtifactPathError::NotFile`] without blocking. On Windows every component from the volume root down
/// is opened with `FILE_FLAG_OPEN_REPARSE_POINT` and held without `FILE_SHARE_DELETE`, so a symlink or
/// junction anywhere is [`ArtifactPathError::Symlink`] and an opened ancestor cannot be renamed mid-read;
/// the leaf's canonical path and file identity are then rechecked against the root. Device-namespace and
/// non-disk verbatim roots are `Unsupported`. Reads stop at `MAX_ARTIFACT_BYTES`. The bytes are what
/// [`super::artifact_sha256`] digests. Fails closed with `Unsupported` off unix and Windows.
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
    let mut hook = Some(hook);
    read_artifact_with_step_hook(root, relative, move |step| {
        if step == 0
            && let Some(hook) = hook.take()
        {
            hook();
        }
    })
}

/// [`read_artifact`] with `on_dir_open(step)` run after the root fd is open (`step == 0`) and after
/// each intermediate directory is opened (`step == 1, 2, ...`), so tests can race later segments.
#[doc(hidden)]
pub fn read_artifact_with_step_hook(
    root: &Path,
    relative: &str,
    on_dir_open: impl FnMut(usize),
) -> Result<Vec<u8>, ArtifactPathError> {
    let segments = validate_relative(relative)?;
    #[cfg(unix)]
    {
        read_beneath(root, &segments, on_dir_open)
    }
    #[cfg(windows)]
    {
        read_beneath(root, &segments, on_dir_open)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (root, segments, on_dir_open);
        Err(ArtifactPathError::Unsupported)
    }
}

#[cfg(unix)]
fn dir_flags() -> rustix::fs::OFlags {
    use rustix::fs::OFlags;
    // Linux O_PATH works on search-only (0111) ancestors; O_DIRECTORY|O_NOFOLLOW still rejects symlinks.
    #[cfg(target_os = "linux")]
    {
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
    #[cfg(not(target_os = "linux"))]
    {
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
}

#[cfg(unix)]
fn open_dir_component(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
    dir_flags: rustix::fs::OFlags,
) -> Result<std::os::fd::OwnedFd, ArtifactPathError> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, statat};

    match rustix::fs::openat(dir, name, dir_flags | OFlags::NOFOLLOW, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::LOOP) => Err(ArtifactPathError::Symlink),
        // O_DIRECTORY|O_NOFOLLOW yields NOTDIR for symlinks under O_PATH, so classify by lstat.
        Err(rustix::io::Errno::NOTDIR) => Err(match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) if FileType::from_raw_mode(s.st_mode) == FileType::Symlink => {
                ArtifactPathError::Symlink
            }
            _ => ArtifactPathError::NotFound,
        }),
        Err(e) => Err(io(&e.into())),
    }
}

/// Opens `root` from `/` or `.` one component at a time with `O_NOFOLLOW|O_DIRECTORY`, so neither
/// a symlinked root nor a symlinked ancestor is ever traversed.
#[cfg(unix)]
fn open_root_dir(root: &Path) -> Result<std::os::fd::OwnedFd, ArtifactPathError> {
    use rustix::fs::{CWD, Mode, openat};

    if root.as_os_str().is_empty() {
        return Err(ArtifactPathError::Empty);
    }
    let dir_flags = dir_flags();
    let base = if root.is_absolute() { "/" } else { "." };
    let mut dir = openat(CWD, base, dir_flags, Mode::empty()).map_err(|e| io(&e.into()))?;
    for component in root.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => return Err(ArtifactPathError::Traversal),
            Component::Normal(name) => dir = open_dir_component(&dir, name, dir_flags)?,
            Component::Prefix(_) => return Err(ArtifactPathError::Unsupported),
        }
    }
    Ok(dir)
}

#[cfg(unix)]
fn read_beneath(
    root: &Path,
    segments: &[&str],
    mut on_dir_open: impl FnMut(usize),
) -> Result<Vec<u8>, ArtifactPathError> {
    use std::io::Read;

    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};

    let errno = |e: rustix::io::Errno| io(&e.into());
    let dir_flags = dir_flags();
    let mut dir = open_root_dir(root)?;
    on_dir_open(0);
    let (name, parents) = segments.split_last().ok_or(ArtifactPathError::Empty)?;
    for (index, segment) in parents.iter().enumerate() {
        dir = open_dir_component(&dir, segment.as_ref(), dir_flags)?;
        on_dir_open(index + 1);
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

/// Opens `path` itself (never a reparse target) with `access`, sharing read/write but not delete so the
/// handle pins its name.
#[cfg(windows)]
fn open_pinned(path: &Path, access: u32) -> Result<std::fs::File, ArtifactPathError> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    std::fs::OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| io(&e))
}

/// The leaf is read, so it needs `GENERIC_READ`.
#[cfg(windows)]
fn open_pinned_file(path: &Path) -> Result<std::fs::File, ArtifactPathError> {
    use windows_sys::Win32::Foundation::GENERIC_READ;

    open_pinned(path, GENERIC_READ)
}

#[cfg(windows)]
fn is_reparse_point(file: &std::fs::File) -> Result<bool, ArtifactPathError> {
    use std::os::windows::fs::MetadataExt;

    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let meta = file.metadata().map_err(|e| io(&e))?;
    Ok(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(windows)]
/// Directories need no `FILE_LIST_DIRECTORY`: `FILE_TRAVERSE` (== `FILE_EXECUTE`) already counts as read
/// access in `IoCheckShareAccess`, so withholding `FILE_SHARE_DELETE` still blocks rename and delete.
fn open_pinned_dir(path: &Path) -> Result<std::fs::File, ArtifactPathError> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_TRAVERSE};

    let dir = open_pinned(path, FILE_TRAVERSE | FILE_READ_ATTRIBUTES)?;
    if is_reparse_point(&dir)? {
        return Err(ArtifactPathError::Symlink);
    }
    if !dir.metadata().map_err(|e| io(&e))?.is_dir() {
        return Err(ArtifactPathError::NotFound);
    }
    Ok(dir)
}

#[cfg(windows)]
fn file_identity(file: &std::fs::File) -> Result<(u64, u64), ArtifactPathError> {
    let info = winapi_util::file::information(file).map_err(|e| io(&e))?;
    let (serial, index) = (info.volume_serial_number(), info.file_index());
    if !crate::routing::accounts::is_unique_file_id(serial, index) {
        return Err(ArtifactPathError::Unsupported);
    }
    Ok((serial, index))
}

/// The `(volume, file index)` of the object at `path` itself, opened without following a reparse point.
#[cfg(windows)]
fn path_identity(path: &Path) -> Result<(u64, u64), ArtifactPathError> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| io(&e))?;
    file_identity(&file)
}

/// Splits an absolute disk or UNC path into a verbatim root (`\\?\C:\`, `\\?\UNC\server\share\`) and validated names.
#[cfg(windows)]
fn to_verbatim(
    absolute: &Path,
) -> Result<(std::ffi::OsString, Vec<std::ffi::OsString>), ArtifactPathError> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Prefix;

    let has_separator = |name: &std::ffi::OsStr| {
        name.encode_wide()
            .any(|unit| unit == u16::from(b'/') || unit == u16::from(b'\\'))
    };
    let mut components = absolute.components().peekable();
    let (mut root, share_root) = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => (
                OsString::from(format!(r"\\?\{}:", char::from(drive))),
                false,
            ),
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                if server.is_empty()
                    || share.is_empty()
                    || has_separator(server)
                    || has_separator(share)
                {
                    return Err(ArtifactPathError::Unsupported);
                }
                let mut unc = OsString::from(r"\\?\UNC\");
                unc.push(server);
                unc.push(r"\");
                unc.push(share);
                (unc, true)
            }
            Prefix::DeviceNS(_) | Prefix::Verbatim(_) => {
                return Err(ArtifactPathError::Unsupported);
            }
        },
        _ => return Err(ArtifactPathError::Unsupported),
    };
    // A share is always rooted, but `\\?\UNC\server\share` without a trailing `\` yields no `RootDir`.
    if components.next_if_eq(&Component::RootDir).is_none() && !share_root {
        return Err(ArtifactPathError::Unsupported);
    }
    root.push(r"\");
    let mut names = Vec::new();
    for component in components {
        match component {
            Component::Normal(name) if has_separator(name) => {
                return Err(ArtifactPathError::BadSegment);
            }
            Component::Normal(name) => names.push(name.to_owned()),
            Component::CurDir => return Err(ArtifactPathError::BadSegment),
            Component::ParentDir => return Err(ArtifactPathError::Traversal),
            Component::Prefix(_) | Component::RootDir => {
                return Err(ArtifactPathError::Unsupported);
            }
        }
    }
    Ok((root, names))
}

/// Appends one validated name by string concatenation, so std's `PathBuf::push` never reparses a verbatim path.
#[cfg(windows)]
fn verbatim_child(parent: &Path, name: &std::ffi::OsStr) -> std::path::PathBuf {
    use std::os::windows::ffi::OsStrExt;

    let mut child = parent.as_os_str().to_owned();
    if parent.as_os_str().encode_wide().last() != Some(u16::from(b'\\')) {
        child.push(r"\");
    }
    child.push(name);
    child.into()
}

/// Opens and holds every directory from the volume or UNC share root down to `root` (the last entry).
#[cfg(windows)]
fn open_root_chain(
    root: &Path,
) -> Result<(std::path::PathBuf, Vec<std::fs::File>), ArtifactPathError> {
    use std::path::{PathBuf, Prefix};

    if root.as_os_str().is_empty() {
        return Err(ArtifactPathError::Empty);
    }
    for component in root.components() {
        match component {
            Component::ParentDir => return Err(ArtifactPathError::Traversal),
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(_)
                | Prefix::VerbatimDisk(_)
                | Prefix::UNC(..)
                | Prefix::VerbatimUNC(..) => {}
                Prefix::DeviceNS(_) | Prefix::Verbatim(_) => {
                    return Err(ArtifactPathError::Unsupported);
                }
            },
            Component::RootDir | Component::CurDir | Component::Normal(_) => {}
        }
    }
    // `absolute` also resolves drive-relative (`C:dir`) and rooted (`\dir`) roots; `..` is refused above.
    let absolute = std::path::absolute(root).map_err(|e| io(&e))?;
    let (volume, names) = to_verbatim(&absolute)?;
    let mut current = PathBuf::from(volume);
    let mut held = vec![open_pinned_dir(&current)?];
    for name in &names {
        current = verbatim_child(&current, name);
        held.push(open_pinned_dir(&current)?);
    }
    Ok((current, held))
}

#[cfg(windows)]
fn read_beneath(
    root: &Path,
    segments: &[&str],
    mut on_dir_open: impl FnMut(usize),
) -> Result<Vec<u8>, ArtifactPathError> {
    use std::io::Read;

    let (mut current, mut held_dirs) = open_root_chain(root)?;
    let root_index = held_dirs.len() - 1;
    on_dir_open(0);
    let (name, parents) = segments.split_last().ok_or(ArtifactPathError::Empty)?;
    for (index, segment) in parents.iter().enumerate() {
        current = verbatim_child(&current, segment.as_ref());
        held_dirs.push(open_pinned_dir(&current)?);
        on_dir_open(index + 1);
    }
    let leaf_path = verbatim_child(&current, name.as_ref());
    let file = open_pinned_file(&leaf_path)?;
    if is_reparse_point(&file)? {
        return Err(ArtifactPathError::Symlink);
    }
    let meta = file.metadata().map_err(|e| io(&e))?;
    if !meta.is_file() {
        return Err(ArtifactPathError::NotFile);
    }
    if meta.len() > MAX_ARTIFACT_BYTES as u64 {
        return Err(ArtifactPathError::TooLarge);
    }

    for dir in &held_dirs {
        if is_reparse_point(dir)? {
            return Err(ArtifactPathError::Symlink);
        }
    }
    use std::os::windows::io::AsHandle;
    let canon_root =
        crate::ipc::final_path_by_handle(held_dirs[root_index].as_handle()).map_err(|e| io(&e))?;
    let canon_leaf = crate::ipc::final_path_by_handle(file.as_handle()).map_err(|e| io(&e))?;
    if !canon_leaf.starts_with(&canon_root) || canon_leaf == canon_root {
        return Err(ArtifactPathError::Symlink);
    }
    if path_identity(&canon_leaf)? != file_identity(&file)?
        || path_identity(&canon_root)? != file_identity(&held_dirs[root_index])?
    {
        return Err(ArtifactPathError::Symlink);
    }

    let mut bytes = Vec::new();
    (&file)
        .take(MAX_ARTIFACT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io(&e))?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(ArtifactPathError::TooLarge);
    }
    Ok(bytes)
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn colon_and_non_normal_segments_are_rejected() {
        for relative in [
            "C:foo.akort.design.json",
            "c:login.akort.design.json",
            "a.akort.design.json:stream",
            "a.akort.design.json::$DATA",
            "dir:ads/login.akort.design.json",
            "a/b:c/login.akort.design.json",
            ":.akort.design.json",
        ] {
            assert_eq!(
                validate_relative(relative),
                Err(ArtifactPathError::BadSegment),
                "{relative}"
            );
        }
        assert_eq!(
            validate_relative("C:/login.akort.design.json"),
            Err(if cfg!(windows) {
                ArtifactPathError::Absolute
            } else {
                ArtifactPathError::BadSegment
            })
        );
        assert_eq!(
            validate_relative("a/./login.akort.design.json"),
            Err(ArtifactPathError::BadSegment)
        );
        assert_eq!(
            validate_relative("a/b/login.akort.design.json"),
            Ok(vec!["a", "b", "login.akort.design.json"])
        );
    }
}

#[cfg(test)]
mod test_support {
    use std::path::{Path, PathBuf};

    use super::NATIVE_SUFFIX;

    pub(super) struct TempDir(PathBuf);

    impl TempDir {
        pub(super) fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("akort-design-path-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            // Unix temp dirs can sit behind symlinks (macOS `/var`); Windows keeps the non-verbatim form.
            #[cfg(unix)]
            let path = std::fs::canonicalize(&path).expect("canonicalize temp dir");
            Self(path)
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn write(root: &Path, relative: &str, content: &[u8]) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, content).expect("write file");
    }

    pub(super) fn native(name: &str) -> String {
        format!("{name}{NATIVE_SUFFIX}")
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::os::windows::process::CommandExt;
    use std::path::Path;

    use super::test_support::{TempDir, native, write};
    use super::*;

    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

    fn junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .raw_arg(format!(
                "/C mklink /J \"{}\" \"{}\"",
                link.display(),
                target.display()
            ))
            .stdout(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "mklink /J {}", link.display());
    }

    #[test]
    fn reads_under_root_and_nested_dirs() {
        let root = TempDir::new("win-read");
        write(root.path(), &native("login"), b"top");
        write(root.path(), &format!("a/b/{}", native("login")), b"nested");
        assert_eq!(
            read_artifact(root.path(), &native("login")).unwrap(),
            b"top"
        );
        assert_eq!(
            read_artifact(root.path(), &format!("a/b/{}", native("login"))).unwrap(),
            b"nested"
        );
        let verbatim = std::fs::canonicalize(root.path()).expect("canonical root");
        assert_eq!(read_artifact(&verbatim, &native("login")).unwrap(), b"top");
        assert_eq!(
            read_artifact(root.path(), &native("missing")).expect_err("missing"),
            ArtifactPathError::NotFound
        );
        assert_eq!(
            read_artifact(&root.path().join("nope"), &native("login")).expect_err("missing root"),
            ArtifactPathError::NotFound
        );
        assert_eq!(
            read_artifact(Path::new("."), &native("does-not-exist")).expect_err("relative root"),
            ArtifactPathError::NotFound
        );
        assert_eq!(
            read_artifact(&root.path().join("a/../a"), &native("login")).expect_err("dotdot"),
            ArtifactPathError::Traversal
        );
        assert_eq!(
            read_artifact(Path::new(""), &native("login")).expect_err("empty root"),
            ArtifactPathError::Empty
        );
    }

    #[test]
    fn junctions_anywhere_are_rejected() {
        let temp = TempDir::new("win-junction");
        let real = TempDir::new("win-junction-real");
        write(real.path(), &native("login"), b"secret");
        write(real.path(), &format!("sub/{}", native("login")), b"secret");

        let root_link = temp.path().join("root-link");
        junction(&root_link, real.path());
        assert_eq!(
            read_artifact(&root_link, &native("login")).expect_err("junction root"),
            ArtifactPathError::Symlink
        );
        assert_eq!(
            read_artifact(&root_link.join("sub"), &native("login")).expect_err("junction ancestor"),
            ArtifactPathError::Symlink
        );

        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).expect("root");
        junction(&root.join("mid"), real.path());
        assert_eq!(
            read_artifact(&root, &format!("mid/{}", native("login"))).expect_err("junction dir"),
            ArtifactPathError::Symlink
        );
        junction(&root.join(native("leaf")), &real.path().join("sub"));
        assert_eq!(
            read_artifact(&root, &native("leaf")).expect_err("junction leaf"),
            ArtifactPathError::Symlink
        );
    }

    #[test]
    fn file_symlink_leaf_is_rejected() {
        let root = TempDir::new("win-symlink");
        let outside = TempDir::new("win-symlink-outside");
        write(outside.path(), &native("secret"), b"secret");
        let link = root.path().join(native("login"));
        match std::os::windows::fs::symlink_file(outside.path().join(native("secret")), &link) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                eprintln!("skipping: creating file symlinks needs SeCreateSymbolicLinkPrivilege");
                return;
            }
            Err(error) => panic!("symlink_file: {error}"),
        }
        assert_eq!(
            read_artifact(root.path(), &native("login")).expect_err("symlinked leaf"),
            ArtifactPathError::Symlink
        );
    }

    fn spelled(path: &str) -> Result<String, ArtifactPathError> {
        let (root, names) = to_verbatim(Path::new(path))?;
        let joined = names
            .iter()
            .fold(std::path::PathBuf::from(root), |parent, name| {
                verbatim_child(&parent, name)
            });
        Ok(joined.into_os_string().into_string().expect("utf-8"))
    }

    #[test]
    fn walk_uses_one_verbatim_spelling() {
        for (input, expected) in [
            (r"C:\a\b.", r"\\?\C:\a\b."),
            (r"\\?\C:\a", r"\\?\C:\a"),
            (r"C:\", r"\\?\C:\"),
            (r"\\?\C:\", r"\\?\C:\"),
            (r"\\?\C:\a\\b\", r"\\?\C:\a\b"),
            (r"\\server\share\dir", r"\\?\UNC\server\share\dir"),
            (r"\\?\UNC\server\share\dir", r"\\?\UNC\server\share\dir"),
            (r"\\server\share", r"\\?\UNC\server\share\"),
            (r"\\server\share\", r"\\?\UNC\server\share\"),
            (r"\\?\UNC\server\share", r"\\?\UNC\server\share\"),
            (r"\\?\UNC\server\share\", r"\\?\UNC\server\share\"),
        ] {
            assert_eq!(spelled(input).as_deref(), Ok(expected), "{input}");
        }
        for (rejected, error) in [
            (r"\\.\pipe\x", ArtifactPathError::Unsupported),
            (r"\\?\C:", ArtifactPathError::Unsupported),
            (r"C:a", ArtifactPathError::Unsupported),
            (r"\\?\UNC\server", ArtifactPathError::Unsupported),
            (r"\\?\UNC\", ArtifactPathError::Unsupported),
            (r"\\?\UNC\ser/ver\share", ArtifactPathError::Unsupported),
            (r"\\?\UNC\server\sh/are", ArtifactPathError::Unsupported),
            (r"\\?\C:\a/..\b", ArtifactPathError::BadSegment),
            (r"\\?\C:\a\.\b", ArtifactPathError::BadSegment),
            (r"\\?\C:\a\..\b", ArtifactPathError::Traversal),
            (r"C:\a\..\b", ArtifactPathError::Traversal),
            (r"\\?\GLOBALROOT\Device", ArtifactPathError::Unsupported),
        ] {
            assert_eq!(spelled(rejected), Err(error), "{rejected}");
        }
        assert_eq!(
            read_artifact(Path::new(r"\\?\C:\a/..\b"), &native("login")),
            Err(ArtifactPathError::BadSegment)
        );
        let root = TempDir::new("win-verbatim");
        write(root.path(), &native("login"), b"top");
        let (opened, held) = open_root_chain(root.path()).expect("open chain");
        assert!(opened.as_os_str().to_string_lossy().starts_with(r"\\?\"));
        assert_eq!(
            std::fs::canonicalize(&opened).unwrap(),
            std::fs::canonicalize(root.path()).unwrap()
        );
        assert!(held.len() >= 2);
    }

    #[test]
    fn held_ancestors_cannot_be_renamed_mid_read() {
        let root = TempDir::new("win-pinned");
        let relative = format!("a/b/{}", native("login"));
        write(root.path(), &relative, b"original");
        let a = root.path().join("a");
        let renamed = root.path().join("a-moved");
        let mut attempted = false;
        let bytes = read_artifact_with_step_hook(root.path(), &relative, |step| {
            if step == 1 {
                assert!(
                    std::fs::rename(&a, &renamed).is_err(),
                    "a held ancestor must not be renamable"
                );
                attempted = true;
            }
        })
        .expect("read stays on the pinned chain");
        assert!(attempted, "rename hook must run");
        assert_eq!(bytes, b"original");
        assert!(a.is_dir() && !renamed.exists());
    }

    #[test]
    fn traverse_only_dir_handle_still_blocks_delete_and_rename() {
        let root = TempDir::new("win-traverse");
        let empty = root.path().join("empty");
        std::fs::create_dir(&empty).expect("empty dir");
        let held = open_pinned_dir(&empty).expect("pin with FILE_TRAVERSE | FILE_READ_ATTRIBUTES");
        assert!(
            std::fs::remove_dir(&empty).is_err(),
            "held dir must not be deletable"
        );
        assert!(
            std::fs::rename(&empty, root.path().join("moved")).is_err(),
            "held dir must not be renamable"
        );
        drop(held);
        std::fs::remove_dir(&empty).expect("released dir is deletable");
    }

    struct ResetAcl(std::path::PathBuf);

    impl Drop for ResetAcl {
        fn drop(&mut self) {
            let _ = std::process::Command::new("icacls")
                .arg(&self.0)
                .arg("/reset")
                .output();
        }
    }

    fn icacls(path: &Path, args: &[&str]) {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .expect("run icacls");
        assert!(output.status.success(), "icacls {args:?}: {output:?}");
    }

    #[test]
    fn traverse_only_acl_dirs_are_pinned_and_walked() {
        let temp = TempDir::new("win-traverse-acl");
        let sid = crate::ipc::current_user_sid().expect("current user sid");
        let traverse_only = format!("*{sid}:(X,RA,S)");

        let dir = temp.path().join("dir");
        std::fs::create_dir(&dir).expect("dir");
        {
            let _reset = ResetAcl(dir.clone());
            icacls(&dir, &["/inheritance:r", "/grant:r", &traverse_only]);
            assert!(
                std::fs::read_dir(&dir).is_err(),
                "negative control: dir is listable"
            );
            let held = open_pinned_dir(&dir).expect("pin a traverse-only dir");
            let removed = std::fs::remove_dir(&dir).expect_err("held dir was deleted");
            assert_eq!(removed.raw_os_error(), Some(32), "{removed}");
            let moved = temp.path().join("moved");
            let renamed = std::fs::rename(&dir, &moved).expect_err("held dir was renamed");
            assert_eq!(renamed.raw_os_error(), Some(32), "{renamed}");
            drop(held);
            std::fs::rename(&dir, &moved).expect("released dir is renamable");
            std::fs::remove_dir(&moved).expect("released dir is deletable");
        }

        let anc = temp.path().join("anc");
        let root = anc.join("root");
        write(&root, &native("login"), b"payload");
        icacls(&root, &["/grant", &format!("*{sid}:(OI)(CI)F")]);
        let _reset = ResetAcl(anc.clone());
        icacls(&anc, &["/inheritance:r", "/grant:r", &traverse_only]);
        assert!(
            std::fs::read_dir(&anc).is_err(),
            "negative control: anc is listable"
        );
        assert_eq!(
            read_artifact(&root, &native("login")).expect("read through a traverse-only ancestor"),
            b"payload"
        );
    }

    #[test]
    fn device_and_global_roots_are_unsupported() {
        for root in [
            r"\\.\pipe\akort-test",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
        ] {
            assert_eq!(
                read_artifact(Path::new(root), &native("login")).expect_err(root),
                ArtifactPathError::Unsupported,
                "{root}"
            );
        }
    }

    #[test]
    fn directory_leaf_and_oversized_files_are_refused() {
        let root = TempDir::new("win-leaf");
        std::fs::create_dir_all(root.path().join(native("dir"))).expect("dir leaf");
        assert_eq!(
            read_artifact(root.path(), &native("dir")).expect_err("directory leaf"),
            ArtifactPathError::NotFile
        );
        write(
            root.path(),
            &native("big"),
            &vec![b'x'; MAX_ARTIFACT_BYTES + 1],
        );
        assert_eq!(
            read_artifact(root.path(), &native("big")).expect_err("oversized"),
            ArtifactPathError::TooLarge
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use super::test_support::{TempDir, native, write};
    use super::*;

    #[test]
    fn root_symlinks_and_traversal_are_rejected() {
        let temp = TempDir::new("root");
        let real = TempDir::new("real");
        write(real.path(), &native("login"), b"{}");
        let link = temp.path().join("link");
        symlink(real.path(), &link).expect("root link");

        assert_eq!(
            read_artifact(&link, &native("login")).expect_err("root symlink"),
            ArtifactPathError::Symlink
        );
        assert_eq!(
            read_artifact(Path::new(&format!("{}/", link.display())), &native("login"))
                .expect_err("root symlink with trailing slash"),
            ArtifactPathError::Symlink
        );

        let linked = temp.path().join("linked");
        symlink(real.path(), &linked).expect("ancestor link");
        assert_eq!(
            read_artifact(&linked.join("sub"), &native("login")).expect_err("symlinked ancestor"),
            ArtifactPathError::Symlink
        );
        std::fs::create_dir_all(temp.path().join("sub")).expect("sub dir");
        assert_eq!(
            read_artifact(&temp.path().join("sub/../sub"), &native("login"))
                .expect_err("dotdot root"),
            ArtifactPathError::Traversal
        );
        assert_eq!(
            read_artifact(Path::new(""), &native("login")).expect_err("empty root"),
            ArtifactPathError::Empty
        );
        read_artifact(real.path(), &native("login")).expect("plain root still reads");
    }

    fn swap_dir_for_symlink(dir: &Path, target: &Path) {
        std::fs::remove_dir_all(dir).expect("rm dir");
        symlink(target, dir).expect("swap dir for symlink");
    }

    #[test]
    fn step_hook_swap_next_dir_and_leaf_after_first_dir_open() {
        let root = TempDir::new("step-swap");
        let outside = TempDir::new("step-outside");
        write(root.path(), &format!("a/b/{}", native("login")), b"inside");
        write(outside.path(), &native("login"), b"secret");

        let root_path = root.path().to_path_buf();
        let relative = format!("a/b/{}", native("login"));
        let b = root.path().join("a/b");
        let target = outside.path().to_path_buf();
        let mut swapped = false;
        let result = read_artifact_with_step_hook(&root_path, &relative, |step| {
            if step == 1 {
                swap_dir_for_symlink(&b, &target);
                swapped = true;
            }
        });
        assert!(swapped, "swap hook must run");
        assert_eq!(result.expect_err("swapped b"), ArtifactPathError::Symlink);

        let leaf_root = TempDir::new("step-leaf");
        write(
            leaf_root.path(),
            &format!("a/{}", native("login")),
            b"inside",
        );
        let leaf = leaf_root.path().join(format!("a/{}", native("login")));
        let outside_leaf = outside.path().join(native("login"));
        let root_path = leaf_root.path().to_path_buf();
        let relative = format!("a/{}", native("login"));
        let mut swapped = false;
        let result = read_artifact_with_step_hook(&root_path, &relative, |step| {
            if step == 1 {
                std::fs::remove_file(&leaf).expect("rm leaf");
                symlink(&outside_leaf, &leaf).expect("swap leaf for symlink");
                swapped = true;
            }
        });
        assert!(swapped, "swap hook must run");
        assert_eq!(
            result.expect_err("swapped leaf"),
            ArtifactPathError::Symlink
        );
    }

    #[test]
    fn step_hook_swap_opened_dir_stays_pinned_to_original_inode() {
        for relative in [
            format!("a/b/{}", native("login")),
            format!("a/{}", native("login")),
        ] {
            let root = TempDir::new("pinned");
            let outside = TempDir::new("pinned-outside");
            write(root.path(), &relative, b"original");
            write(outside.path(), &native("login"), b"secret");
            let a = root.path().join("a");
            let renamed = root.path().join("a-moved");
            let target = outside.path().to_path_buf();
            let root_path = root.path().to_path_buf();
            let mut swapped = false;
            let result = read_artifact_with_step_hook(&root_path, &relative, |step| {
                if step == 1 {
                    std::fs::rename(&a, &renamed).expect("move opened dir");
                    symlink(&target, &a).expect("swap a for symlink");
                    swapped = true;
                }
            })
            .expect("read stays pinned to the opened dir");
            assert!(swapped, "swap hook must run");
            assert_eq!(result, b"original", "{relative}");
        }
    }

    #[test]
    fn relative_root_and_non_directory_root() {
        assert_eq!(
            read_artifact(Path::new("."), &native("does-not-exist"))
                .expect_err("missing artifact under relative root"),
            ArtifactPathError::NotFound
        );
        let temp = TempDir::new("file-root");
        let file = temp.path().join("not-a-dir");
        std::fs::write(&file, b"x").expect("write regular file");
        let result = read_artifact(&file, &native("login"));
        assert!(
            result.is_err(),
            "regular file root must not be read as a directory: {result:?}"
        );
    }

    #[cfg(target_os = "linux")]
    struct RestoreMode<'a>(&'a Path, std::fs::Permissions);

    #[cfg(target_os = "linux")]
    impl Drop for RestoreMode<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, self.1.clone());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn search_only_ancestor_still_traversed_and_symlinks_rejected() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new("search-only");
        let outside = TempDir::new("search-only-outside");
        write(outside.path(), &native("secret"), b"secret");
        let ancestor = temp.path().join("0111");
        let root = ancestor.join("root");
        write(&root, &format!("sub/{}", native("login")), b"payload");
        symlink(
            outside.path().join(native("secret")),
            root.join(format!("sub/{}", native("link"))),
        )
        .expect("file symlink");
        symlink(outside.path(), root.join("linkdir")).expect("dir symlink");
        symlink(outside.path(), ancestor.join("rootlink")).expect("ancestor symlink");

        let original = std::fs::metadata(&ancestor)
            .expect("stat ancestor")
            .permissions();
        std::fs::set_permissions(&ancestor, std::fs::Permissions::from_mode(0o111))
            .expect("chmod 0111");
        let _restore = RestoreMode(&ancestor, original);

        if rustix::process::geteuid().is_root() {
            let _ = std::fs::set_permissions(&ancestor, std::fs::Permissions::from_mode(0o755));
            return;
        }
        let bytes = read_artifact(&root, &format!("sub/{}", native("login")))
            .expect("read beneath search-only ancestor");
        assert_eq!(bytes, b"payload");
        assert_eq!(
            read_artifact(&root, &format!("sub/{}", native("link"))).expect_err("symlinked leaf"),
            ArtifactPathError::Symlink
        );
        assert_eq!(
            read_artifact(&root, &format!("linkdir/{}", native("secret")))
                .expect_err("symlinked dir"),
            ArtifactPathError::Symlink
        );
        assert_eq!(
            read_artifact(
                &ancestor.join("rootlink"),
                &format!("sub/{}", native("login"))
            )
            .expect_err("symlinked root"),
            ArtifactPathError::Symlink
        );
    }
}
