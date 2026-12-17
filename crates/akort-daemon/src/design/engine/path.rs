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
    #[cfg(not(unix))]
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
    use std::path::Component;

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

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("akort-design-path-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            let path = std::fs::canonicalize(&path).expect("canonicalize temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write(root: &Path, relative: &str, content: &[u8]) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, content).expect("write file");
    }

    fn native(name: &str) -> String {
        format!("{name}{NATIVE_SUFFIX}")
    }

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
