// SPDX-License-Identifier: AGPL-3.0-only
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub const AKORT_DESIGN_BIN_ENV: &str = "AKORT_DESIGN_BIN";

#[cfg(windows)]
const BINARY_NAME: &str = "akort-design.exe";
#[cfg(not(windows))]
const BINARY_NAME: &str = "akort-design";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryResolutionSource {
    EnvOverride,
    ExecutableSibling,
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AkortDesignBinaryResolution {
    Available {
        path: PathBuf,
        source: BinaryResolutionSource,
    },
    Unavailable {
        reason: String,
    },
}

pub fn is_executable_file(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => format!("{} does not exist", path.display()),
        _ => format!("{} is not accessible: {err}", path.display()),
    })?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    #[cfg(unix)]
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 {
        return Err(format!("{} is not executable", path.display()));
    }
    Ok(())
}

pub fn canonical_executable_file(path: &Path) -> Result<PathBuf, String> {
    is_executable_file(path)?;
    std::fs::canonicalize(path)
        .map_err(|err| format!("{} could not be canonicalized: {err}", path.display()))
}

fn try_candidate(
    path: PathBuf,
    source: BinaryResolutionSource,
    rejected: &mut Option<String>,
) -> Option<AkortDesignBinaryResolution> {
    match canonical_executable_file(&path) {
        Ok(path) => Some(AkortDesignBinaryResolution::Available { path, source }),
        Err(reason) => {
            if path.exists() && rejected.is_none() {
                *rejected = Some(reason);
            }
            None
        }
    }
}

pub fn resolve_akort_design_binary_with(
    env_override: Option<&str>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
) -> AkortDesignBinaryResolution {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return AkortDesignBinaryResolution::Unavailable {
                reason: format!("{AKORT_DESIGN_BIN_ENV} is set but empty"),
            };
        }
        let path = PathBuf::from(trimmed);
        return match canonical_executable_file(&path) {
            Ok(path) => AkortDesignBinaryResolution::Available {
                path,
                source: BinaryResolutionSource::EnvOverride,
            },
            Err(reason) => AkortDesignBinaryResolution::Unavailable {
                reason: format!("{AKORT_DESIGN_BIN_ENV} override invalid: {reason}"),
            },
        };
    }

    let mut rejected = None;
    if let Some(dir) = current_exe.and_then(Path::parent)
        && let Some(found) = try_candidate(
            dir.join(BINARY_NAME),
            BinaryResolutionSource::ExecutableSibling,
            &mut rejected,
        )
    {
        return found;
    }

    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths).filter(|d| !d.as_os_str().is_empty()) {
            if let Some(found) = try_candidate(
                dir.join(BINARY_NAME),
                BinaryResolutionSource::Path,
                &mut rejected,
            ) {
                return found;
            }
        }
    }

    let reason = match rejected {
        Some(detail) => format!(
            "{BINARY_NAME} binary unavailable ({detail}); install it on PATH or set {AKORT_DESIGN_BIN_ENV}"
        ),
        None => format!(
            "{BINARY_NAME} binary not found next to akortd or on PATH; set {AKORT_DESIGN_BIN_ENV} to an executable path"
        ),
    };
    AkortDesignBinaryResolution::Unavailable { reason }
}

pub fn resolve_akort_design_binary() -> AkortDesignBinaryResolution {
    let env_raw = std::env::var_os(AKORT_DESIGN_BIN_ENV);
    let env_override = match env_raw.as_deref().map(OsStr::to_str) {
        Some(Some(valid)) => Some(valid),
        Some(None) => {
            return AkortDesignBinaryResolution::Unavailable {
                reason: format!("{AKORT_DESIGN_BIN_ENV} contains non-UTF-8 characters"),
            };
        }
        None => None,
    };
    let (exe, path_var) = (std::env::current_exe().ok(), std::env::var_os("PATH"));
    resolve_akort_design_binary_with(env_override, exe.as_deref(), path_var.as_deref())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(unix)]
    use super::is_executable_file;
    use super::{
        AKORT_DESIGN_BIN_ENV, AkortDesignBinaryResolution as Res, BINARY_NAME,
        BinaryResolutionSource as Src, resolve_akort_design_binary_with as resolve,
    };

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("akd-bin-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_bin(
        dir: &Path,
        name: &str,
        #[cfg_attr(not(unix), allow(unused_variables))] executable: bool,
    ) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            let mode = if executable { 0o755 } else { 0o644 };
            let perm = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(&path, perm).unwrap();
        }
        path
    }

    fn avail(path: PathBuf, source: Src) -> Res {
        Res::Available { path, source }
    }

    fn unavail(res: Res) -> String {
        match res {
            Res::Unavailable { reason } => reason,
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    fn canon(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn env_override_valid_and_invalid_fail_closed() {
        let tmp = TempDir::new();
        let env_bin = write_bin(&tmp.0, "custom-akd", true);
        let sib = tmp.0.join("bin");
        write_bin(&sib, BINARY_NAME, true);
        let exe = sib.join("akortd");
        let ok = resolve(env_bin.to_str(), Some(&exe), Some(sib.as_os_str()));
        assert_eq!(ok, avail(canon(&env_bin), Src::EnvOverride));

        let missing = tmp.0.join("missing-akd");
        let reason = unavail(resolve(missing.to_str(), Some(&exe), Some(sib.as_os_str())));
        assert!(reason.contains(AKORT_DESIGN_BIN_ENV) && reason.contains("does not exist"));

        for blank in ["", "   "] {
            let reason = unavail(resolve(Some(blank), Some(&exe), Some(sib.as_os_str())));
            assert_eq!(reason, format!("{AKORT_DESIGN_BIN_ENV} is set but empty"));
        }
    }

    #[test]
    fn resolves_sibling_before_path() {
        let tmp = TempDir::new();
        let (sib, path_dir) = (tmp.0.join("sib"), tmp.0.join("path"));
        let sib_bin = write_bin(&sib, BINARY_NAME, true);
        write_bin(&path_dir, BINARY_NAME, true);
        let exe = sib.join("akortd");
        let res = resolve(None, Some(&exe), Some(path_dir.as_os_str()));
        assert_eq!(res, avail(canon(&sib_bin), Src::ExecutableSibling));
    }

    #[test]
    fn resolves_from_path_and_skips_non_executable() {
        let tmp = TempDir::new();
        let (bad, good) = (tmp.0.join("bad"), tmp.0.join("good"));
        #[cfg(unix)]
        write_bin(&bad, BINARY_NAME, false);
        #[cfg(not(unix))]
        std::fs::create_dir_all(bad.join(BINARY_NAME)).unwrap();
        let good_bin = write_bin(&good, BINARY_NAME, true);
        let joined = std::env::join_paths([&bad, &good]).unwrap();
        assert_eq!(
            resolve(None, None, Some(&joined)),
            avail(canon(&good_bin), Src::Path)
        );
    }

    #[test]
    fn canonicalizes_relative_and_symlink_overrides() {
        let tmp = TempDir::new();
        let sub = tmp.0.join("nested");
        let real_bin = write_bin(&sub, "real-akd", true);
        let dotted = sub.join("..").join("nested").join("real-akd");
        let res = resolve(dotted.to_str(), None, None);
        assert_eq!(res, avail(canon(&real_bin), Src::EnvOverride));

        #[cfg(unix)]
        {
            let link = tmp.0.join("link-akd");
            std::os::unix::fs::symlink(&real_bin, &link).unwrap();
            let via_link = resolve(link.to_str(), None, None);
            assert_eq!(via_link, avail(canon(&real_bin), Src::EnvOverride));
        }

        if let Ok(cwd) = std::env::current_dir()
            && let Some(parent) = cwd.parent()
        {
            let probe_dir = TempDir::new();
            let probe = write_bin(&probe_dir.0, "rel-akd", true);
            let mut rel = PathBuf::from(".");
            for _ in cwd.components() {
                rel.push("..");
            }
            for comp in probe.components().skip(1) {
                rel.push(comp);
            }
            assert!(!rel.is_absolute());
            let _ = parent;
            let via_rel = resolve(rel.to_str(), None, None);
            assert_eq!(via_rel, avail(canon(&probe), Src::EnvOverride));
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_executable_and_follows_symlink() {
        let tmp = TempDir::new();
        let non_exec = write_bin(&tmp.0, "plain", false);
        assert!(
            is_executable_file(&non_exec)
                .unwrap_err()
                .contains("not executable")
        );
        assert!(
            is_executable_file(&tmp.0)
                .unwrap_err()
                .contains("regular file")
        );
        let real_bin = write_bin(&tmp.0, "real-akd", true);
        let link = tmp.0.join("link-akd");
        std::os::unix::fs::symlink(&real_bin, &link).unwrap();
        assert!(is_executable_file(&link).is_ok());
    }

    #[test]
    fn missing_binary_returns_crisp_diagnostic() {
        let tmp = TempDir::new();
        let exe = tmp.0.join("akortd");
        let reason = unavail(resolve(None, Some(&exe), Some(tmp.0.as_os_str())));
        assert!(reason.contains(BINARY_NAME) && reason.contains(AKORT_DESIGN_BIN_ENV));
    }
}
