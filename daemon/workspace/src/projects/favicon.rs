use std::path::Path;

use akort_proto::v1;
use sha2::{Digest, Sha256};

pub const AUTO_FAVICON_CANDIDATES: &[&str] = &[
    "favicon.svg",
    "favicon.png",
    "favicon.ico",
    "brand/app-icon.svg",
    "public/favicon.svg",
    "public/favicon.png",
    "public/favicon.ico",
    "app/icon.svg",
    "app/icon.png",
    "app/icon.ico",
];

fn media_type_for_path(path: &str) -> Result<&'static str, String> {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("svg") => Ok("image/svg+xml"),
        Some("png") => Ok("image/png"),
        Some("ico") => Ok("image/x-icon"),
        Some("webp") => Ok("image/webp"),
        Some("jpg" | "jpeg") => Ok("image/jpeg"),
        _ => Err(format!("unsupported favicon extension: {path}")),
    }
}

fn found_response(
    resolved_path: &str,
    media_type: &str,
    data: Vec<u8>,
) -> v1::GetProjectFaviconResponse {
    v1::GetProjectFaviconResponse {
        found: true,
        sha256: hex::encode(Sha256::digest(&data)),
        data,
        media_type: media_type.to_owned(),
        resolved_path: resolved_path.to_owned(),
    }
}

pub fn resolve_project_favicon(
    project_root: &Path,
    explicit_path: &str,
) -> Result<v1::GetProjectFaviconResponse, String> {
    if !explicit_path.is_empty() {
        akort_proto::validate_favicon_path(explicit_path).map_err(|e| e.to_string())?;
        let media_type = media_type_for_path(explicit_path)?;
        let Some(root) = platform::open_jailed_root(project_root)? else {
            return Ok(v1::GetProjectFaviconResponse::default());
        };
        return match platform::read_jailed_file(&root, explicit_path)? {
            Some(bytes) => Ok(found_response(explicit_path, media_type, bytes)),
            None => Ok(v1::GetProjectFaviconResponse::default()),
        };
    }

    let Some(root) = platform::open_jailed_root(project_root)? else {
        return Ok(v1::GetProjectFaviconResponse::default());
    };
    for candidate in AUTO_FAVICON_CANDIDATES {
        if let Ok(Some(bytes)) = platform::read_jailed_file(&root, candidate) {
            return Ok(found_response(
                candidate,
                media_type_for_path(candidate)?,
                bytes,
            ));
        }
    }
    Ok(v1::GetProjectFaviconResponse::default())
}

#[cfg(unix)]
mod platform {
    use std::io::{ErrorKind, Read};
    use std::os::fd::OwnedFd;
    use std::path::Path;

    use akort_proto::MAX_FAVICON_BYTES;
    use rustix::fs::{FileType, Mode, OFlags};
    use rustix::io::Errno;

    use crate::docs::DiskError;

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NONBLOCK);

    pub(super) struct JailedRoot(OwnedFd);

    pub(super) fn open_jailed_root(root: &Path) -> Result<Option<JailedRoot>, String> {
        match crate::docs::open_root(root) {
            Ok(fd) => Ok(Some(JailedRoot(fd))),
            Err(DiskError::Io(err)) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(DiskError::Escape(reason)) => Err(reason),
            Err(DiskError::Io(err)) => Err(err.to_string()),
        }
    }

    pub(super) fn read_jailed_file(
        root: &JailedRoot,
        rel_path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let segments: Vec<&str> = rel_path.split('/').collect();
        let Some((leaf, parents)) = segments.split_last() else {
            return Err("empty favicon path".into());
        };
        let mut current: Option<OwnedFd> = None;
        for parent in parents {
            let dir = current.as_ref().unwrap_or(&root.0);
            match rustix::fs::openat(dir, *parent, DIR_FLAGS, Mode::empty()) {
                Ok(next) => current = Some(next),
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    return Err(format!(
                        "favicon dir {parent:?} is a symlink or non-directory"
                    ));
                }
                Err(errno) => return Err(std::io::Error::from(errno).to_string()),
            }
        }
        let dir = current.as_ref().unwrap_or(&root.0);
        let fd = match rustix::fs::openat(dir, *leaf, FILE_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err("favicon file is a symlink".into()),
            Err(Errno::ISDIR) => return Err("favicon path is a directory".into()),
            Err(errno) => return Err(std::io::Error::from(errno).to_string()),
        };
        let stat =
            rustix::fs::fstat(&fd).map_err(|errno| std::io::Error::from(errno).to_string())?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err("favicon path is not a regular file".into());
        }
        let mut bytes = Vec::new();
        std::fs::File::from(fd)
            .take(MAX_FAVICON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| err.to_string())?;
        if bytes.len() > MAX_FAVICON_BYTES {
            return Err(format!("favicon exceeds {MAX_FAVICON_BYTES} bytes"));
        }
        Ok(Some(bytes))
    }
}

#[cfg(windows)]
mod platform {
    use std::fs::File;
    use std::io::Read;
    use std::path::{Component, Path, PathBuf};

    use akort_proto::MAX_FAVICON_BYTES;

    use crate::artifacts::win_fs::{self, WinFsError};

    pub(super) struct JailedRoot {
        path: PathBuf,
        held: Vec<File>,
        root_index: usize,
    }

    pub(super) fn open_jailed_root(root: &Path) -> Result<Option<JailedRoot>, String> {
        if !root.is_absolute()
            || root
                .components()
                .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        {
            return Err("project root must be absolute and normalized".into());
        }
        match win_fs::open_root_chain(root) {
            Ok((path, held)) => Ok(Some(JailedRoot {
                root_index: held.len().saturating_sub(1),
                path,
                held,
            })),
            Err(WinFsError::NotFound) => Ok(None),
            Err(err) => Err(format!("project root refused: {err:?}")),
        }
    }

    pub(super) fn read_jailed_file(
        root: &JailedRoot,
        rel_path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let segments: Vec<&str> = rel_path.split('/').collect();
        let Some((leaf, parents)) = segments.split_last() else {
            return Err("empty favicon path".into());
        };
        let mut path = root.path.clone();
        let mut held = Vec::new();
        for parent in parents {
            win_fs::validate_single_segment(parent).map_err(|e| format!("{e:?}"))?;
            let child = win_fs::verbatim_child(&path, parent.as_ref());
            match win_fs::open_pinned_dir(&child) {
                Ok(dir) => held.push(dir),
                Err(WinFsError::NotFound) => return Ok(None),
                Err(err) => return Err(format!("favicon directory refused: {err:?}")),
            }
            path = child;
        }
        win_fs::validate_single_segment(leaf).map_err(|e| format!("{e:?}"))?;
        let leaf_path = win_fs::verbatim_child(&path, leaf.as_ref());
        let file = match win_fs::open_pinned_file(&leaf_path) {
            Ok(file) => file,
            Err(WinFsError::NotFound) => return Ok(None),
            Err(err) => return Err(format!("favicon file refused: {err:?}")),
        };
        if win_fs::is_reparse_point(&file).map_err(|e| format!("{e:?}"))?
            || !file.metadata().map_err(|e| e.to_string())?.is_file()
        {
            return Err("favicon path is a symlink or non-regular file".into());
        }
        win_fs::verify_contained(&root.held, root.root_index, &file)
            .map_err(|e| format!("favicon containment failed: {e:?}"))?;
        let _keep_parents_open = held;
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_FAVICON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > MAX_FAVICON_BYTES {
            return Err(format!("favicon exceeds {MAX_FAVICON_BYTES} bytes"));
        }
        Ok(Some(bytes))
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use std::path::Path;
    pub(super) struct JailedRoot;
    pub(super) fn open_jailed_root(_root: &Path) -> Result<Option<JailedRoot>, String> {
        Err("jailed favicon resolution is unsupported on this platform".into())
    }
    pub(super) fn read_jailed_file(_: &JailedRoot, _: &str) -> Result<Option<Vec<u8>>, String> {
        Err("jailed favicon resolution is unsupported on this platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::session_store::test_support::TempDir;
    use akort_proto::MAX_FAVICON_BYTES;

    fn canonical_temp(prefix: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new(prefix);
        let root = std::fs::canonicalize(&dir.0).expect("canonicalize temp dir");
        (dir, root)
    }

    #[test]
    fn auto_detect_precedence_and_metadata() {
        let (_dir, root) = canonical_temp("favicon-precedence");
        std::fs::create_dir_all(root.join("public")).unwrap();
        std::fs::create_dir_all(root.join("brand")).unwrap();
        std::fs::write(root.join("public/favicon.png"), b"png-bytes").unwrap();
        let res = resolve_project_favicon(&root, "").unwrap();
        assert!(res.found && res.resolved_path == "public/favicon.png");
        assert_eq!(res.media_type, "image/png");
        assert_eq!(res.sha256, hex::encode(Sha256::digest(b"png-bytes")));

        std::fs::write(root.join("brand/app-icon.svg"), b"<svg/>").unwrap();
        assert_eq!(
            resolve_project_favicon(&root, "").unwrap().resolved_path,
            "brand/app-icon.svg"
        );
        std::fs::write(root.join("favicon.ico"), b"ico").unwrap();
        assert_eq!(
            resolve_project_favicon(&root, "").unwrap().resolved_path,
            "favicon.ico"
        );
        std::fs::write(root.join("favicon.svg"), b"<svg>top</svg>").unwrap();
        let top = resolve_project_favicon(&root, "").unwrap();
        assert_eq!(top.resolved_path, "favicon.svg");
        assert_eq!(top.media_type, "image/svg+xml");
        assert_eq!(top.data, b"<svg>top</svg>");
    }

    #[test]
    fn explicit_path_resolves_and_missing_returns_not_found() {
        let (_dir, root) = canonical_temp("favicon-explicit");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(root.join("assets/logo.webp"), b"webp-data").unwrap();
        let found = resolve_project_favicon(&root, "assets/logo.webp").unwrap();
        assert!(found.found && found.media_type == "image/webp" && found.data == b"webp-data");
        let missing = resolve_project_favicon(&root, "assets/missing.png").unwrap();
        assert!(!missing.found);
    }

    #[test]
    fn explicit_path_rejects_traversal_and_invalid_paths() {
        let (_dir, root) = canonical_temp("favicon-traversal");
        for bad in [
            "../secret.png",
            "assets/../../secret.png",
            "/etc/favicon.png",
            "assets\\favicon.png",
            "favicon.txt",
        ] {
            assert!(resolve_project_favicon(&root, bad).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_leaf_and_intermediate_dir_escapes() {
        use std::os::unix::fs::symlink;
        let (_out, outside) = canonical_temp("favicon-outside");
        std::fs::write(outside.join("secret.svg"), b"<svg>s</svg>").unwrap();
        std::fs::write(outside.join("favicon.png"), b"out").unwrap();

        let (_dir, root) = canonical_temp("favicon-symlinks");
        symlink(outside.join("secret.svg"), root.join("favicon.svg")).unwrap();
        symlink(&outside, root.join("public")).unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/icon.png"), b"safe-app").unwrap();

        assert!(resolve_project_favicon(&root, "favicon.svg").is_err());
        assert!(resolve_project_favicon(&root, "public/favicon.png").is_err());
        let auto = resolve_project_favicon(&root, "").unwrap();
        assert!(auto.found && auto.resolved_path == "app/icon.png");
    }

    #[test]
    fn rejects_oversize_favicon_and_accepts_exact_cap() {
        let (_dir, root) = canonical_temp("favicon-oversize");
        std::fs::write(root.join("favicon.svg"), vec![b'x'; MAX_FAVICON_BYTES + 1]).unwrap();
        assert!(resolve_project_favicon(&root, "favicon.svg").is_err());

        std::fs::write(root.join("favicon.png"), vec![b'y'; MAX_FAVICON_BYTES]).unwrap();
        let auto = resolve_project_favicon(&root, "").unwrap();
        assert!(auto.found && auto.resolved_path == "favicon.png");
        assert_eq!(auto.data.len(), MAX_FAVICON_BYTES);
    }
}
