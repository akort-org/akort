//! Atomic replacement of the installed desktop binary, never touching `akortd`.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::fsutil::{create_private_new, fsync_dir, open_regular_nofollow, unique_suffix};

#[cfg(windows)]
const OLD_MARKER: &str = ".old.";

/// A private sibling of `install_path` on the same filesystem, so the final rename is atomic.
pub fn staging_path(install_path: &Path) -> Result<PathBuf, String> {
    let parent = install_path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", install_path.display()))?;
    let name = file_name(install_path)?;
    Ok(parent.join(format!(".{name}.new.{}", unique_suffix())))
}

fn file_name(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no UTF-8 file name", path.display()))
}

/// Swaps `staged_binary` onto `install_path`; on failure `install_path` is unchanged and the temp is removed.
pub fn replace_desktop_binary(staged_binary: &Path, install_path: &Path) -> Result<(), String> {
    let parent = install_path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", install_path.display()))?;
    let meta = std::fs::symlink_metadata(install_path)
        .map_err(|e| format!("cannot inspect {}: {e}", install_path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", install_path.display()));
    }
    let staged_in_place = staged_binary.parent() == Some(parent);
    let tmp = if staged_in_place {
        staged_binary.to_path_buf()
    } else {
        staging_path(install_path)?
    };
    let result = (|| {
        if !staged_in_place {
            copy_synced(staged_binary, &tmp)?;
        }
        install(&tmp, install_path, parent)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn copy_synced(from: &Path, to: &Path) -> Result<(), String> {
    let mut src = open_regular_nofollow(from).map_err(|e| e.to_string())?;
    let mut out = create_private_new(to).map_err(|e| e.to_string())?;
    std::io::copy(&mut src, &mut out).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        out.set_permissions(std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())?;
    out.sync_all().map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn install(tmp: &Path, install_path: &Path, parent: &Path) -> Result<(), String> {
    std::fs::rename(tmp, install_path)
        .map_err(|e| format!("cannot replace {}: {e}", install_path.display()))?;
    fsync_dir(parent).map_err(|e| e.to_string())
}

/// A running Windows executable cannot be overwritten, but it can be renamed aside first.
#[cfg(windows)]
fn install(tmp: &Path, install_path: &Path, parent: &Path) -> Result<(), String> {
    let aside = parent.join(format!(
        ".{}{OLD_MARKER}{}",
        file_name(install_path)?,
        unique_suffix()
    ));
    std::fs::rename(install_path, &aside)
        .map_err(|e| format!("cannot move {} aside: {e}", install_path.display()))?;
    if let Err(err) = std::fs::rename(tmp, install_path) {
        let rollback = std::fs::rename(&aside, install_path);
        return Err(match rollback {
            Ok(()) => format!("cannot install {}: {err}", install_path.display()),
            Err(back) => format!(
                "cannot install {} ({err}) nor restore it from {} ({back})",
                install_path.display(),
                aside.display()
            ),
        });
    }
    fsync_dir(parent).map_err(|e| e.to_string())
}

/// Removes binaries a previous Windows swap moved aside; they are unlocked once that process exited.
pub fn cleanup_stale_old_binaries(install_path: &Path) -> usize {
    #[cfg(windows)]
    {
        let (Some(parent), Ok(name)) = (install_path.parent(), file_name(install_path)) else {
            return 0;
        };
        let prefix = format!(".{name}{OLD_MARKER}");
        let Ok(entries) = std::fs::read_dir(parent) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .filter(|e| std::fs::remove_file(e.path()).is_ok())
            .count()
    }
    #[cfg(not(windows))]
    {
        let _ = install_path;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::tests::TempDir;

    #[test]
    fn swap_replaces_install_path_and_leaves_no_temp() {
        let dir = TempDir::new("swap");
        let install = dir.path().join("akort-desktop");
        std::fs::write(&install, b"old").unwrap();
        let staged = dir.path().join("elsewhere");
        std::fs::create_dir(&staged).unwrap();
        let staged = staged.join("new");
        std::fs::write(&staged, b"new").unwrap();
        replace_desktop_binary(&staged, &install).unwrap();
        assert_eq!(std::fs::read(&install).unwrap(), b"new");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".new."))
            .collect();
        assert!(leftovers.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&install).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
    }

    #[test]
    fn in_place_staging_is_renamed_directly() {
        let dir = TempDir::new("swap-inplace");
        let install = dir.path().join("akort-desktop");
        std::fs::write(&install, b"old").unwrap();
        let tmp = staging_path(&install).unwrap();
        std::fs::write(&tmp, b"new").unwrap();
        replace_desktop_binary(&tmp, &install).unwrap();
        assert_eq!(std::fs::read(&install).unwrap(), b"new");
        assert!(!tmp.exists());
    }

    #[test]
    fn failed_swap_keeps_the_installed_binary() {
        let dir = TempDir::new("swap-fail");
        let install = dir.path().join("akort-desktop");
        std::fs::write(&install, b"old").unwrap();
        assert!(replace_desktop_binary(&dir.path().join("missing"), &install).is_err());
        assert_eq!(std::fs::read(&install).unwrap(), b"old");
        assert!(replace_desktop_binary(&install, &dir.path().join("absent")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_install_path_is_refused() {
        let dir = TempDir::new("swap-link");
        let real = dir.path().join("real");
        std::fs::write(&real, b"old").unwrap();
        let link = dir.path().join("akort-desktop");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let staged = dir.path().join("staged");
        std::fs::write(&staged, b"new").unwrap();
        assert!(replace_desktop_binary(&staged, &link).is_err());
        assert_eq!(std::fs::read(&real).unwrap(), b"old");
    }

    #[test]
    fn cleanup_is_a_no_op_without_old_binaries() {
        let dir = TempDir::new("swap-clean");
        assert_eq!(
            cleanup_stale_old_binaries(&dir.path().join("akort-desktop")),
            0
        );
    }
}
