// SPDX-License-Identifier: AGPL-3.0-only
//! Non-destructive credential import from a detected CLI home into an isolated account home.

use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use zeroize::Zeroizing;

use super::accounts::{AccountError, CASE_INSENSITIVE_PATHS, paths_nest};

pub const MAX_CREDENTIAL_FILE_BYTES: usize = 1024 * 1024;

pub fn provider_credential_allowlist(provider: &str) -> Option<&'static [&'static str]> {
    match provider {
        "claude" => Some(&[".credentials.json", "settings.json"]),
        "codex" => Some(&["auth.json", "config.toml"]),
        "opencode" => Some(&["auth.json", "opencode.json"]),
        "antigravity" => Some(&["credentials.json", "config.json"]),
        _ => None,
    }
}

type StagedFiles = Vec<(&'static str, Zeroizing<Vec<u8>>)>;

#[derive(Debug)]
pub(crate) struct StagedCredentials {
    files: StagedFiles,
}

fn bad_import(reason: impl Into<String>) -> AccountError {
    AccountError::Invalid {
        field: "import_source_path",
        reason: reason.into(),
    }
}

fn too_large(name: &str) -> AccountError {
    bad_import(format!("{name} exceeds {MAX_CREDENTIAL_FILE_BYTES} bytes"))
}

fn validate_normalized_abs(path: &Path, field: &'static str) -> Result<(), AccountError> {
    let err = |reason: &str| AccountError::Invalid {
        field,
        reason: reason.into(),
    };
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(err("must be non-empty without NUL bytes"));
    }
    if !path.is_absolute() {
        return Err(err("must be an absolute path"));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(err("must not contain `.` or `..` components"));
    }
    Ok(())
}

#[cfg(unix)]
fn check_inode_disjoint(
    src_lstat: &fs::Metadata,
    canon_src: &Path,
    canon_state: &Path,
) -> Result<(), AccountError> {
    let st =
        fs::metadata(canon_state).map_err(|e| bad_import(format!("state_dir unreadable: {e}")))?;
    let (state_id, src_id) = ((st.dev(), st.ino()), (src_lstat.dev(), src_lstat.ino()));
    let has_id = |p: &Path, id| {
        p.ancestors()
            .any(|a| fs::metadata(a).is_ok_and(|m| (m.dev(), m.ino()) == id))
    };
    if has_id(canon_src, state_id) || has_id(canon_state, src_id) {
        return Err(bad_import("source path overlaps daemon state directory"));
    }
    Ok(())
}

fn validate_source_home(
    state_dir: &Path,
    source_home: &Path,
) -> Result<fs::Metadata, AccountError> {
    validate_normalized_abs(source_home, "import_source_path")?;
    if paths_nest(source_home, state_dir, CASE_INSENSITIVE_PATHS) {
        return Err(bad_import("source path must be disjoint from state_dir"));
    }
    let lstat = fs::symlink_metadata(source_home)
        .map_err(|e| bad_import(format!("source directory inaccessible: {e}")))?;
    if lstat.file_type().is_symlink() {
        return Err(bad_import("source directory must not be a symlink"));
    }
    if !lstat.is_dir() {
        return Err(bad_import("source path must be a directory"));
    }
    let canon_src = fs::canonicalize(source_home)
        .map_err(|e| bad_import(format!("source directory does not resolve: {e}")))?;
    let canon_state = fs::canonicalize(state_dir)
        .map_err(|e| bad_import(format!("state_dir does not resolve: {e}")))?;
    if paths_nest(&canon_src, &canon_state, CASE_INSENSITIVE_PATHS) {
        return Err(bad_import("source path must be disjoint from state_dir"));
    }
    #[cfg(unix)]
    check_inode_disjoint(&lstat, &canon_src, &canon_state)?;
    Ok(lstat)
}

fn read_bounded(
    name: &str,
    file: fs::File,
    hint: usize,
) -> Result<Zeroizing<Vec<u8>>, AccountError> {
    let mut buf = Vec::with_capacity(hint.min(MAX_CREDENTIAL_FILE_BYTES));
    file.take(MAX_CREDENTIAL_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| bad_import(format!("cannot read {name}: {e}")))?;
    if buf.len() > MAX_CREDENTIAL_FILE_BYTES {
        return Err(too_large(name));
    }
    Ok(Zeroizing::new(buf))
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn read_allowlisted_files(
    source_home: &Path,
    lstat: &fs::Metadata,
    allowlist: &[&'static str],
    expected_uid: u32,
) -> Result<StagedFiles, AccountError> {
    use rustix::fs::{FileType, Mode, OFlags};
    use rustix::io::Errno;

    let dflags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let dir_fd = rustix::fs::open(source_home, dflags, Mode::empty()).map_err(|e| match e {
        Errno::LOOP => bad_import("source directory must not be a symlink"),
        other => bad_import(format!("cannot open source directory: {other}")),
    })?;
    let dstat = rustix::fs::fstat(&dir_fd)
        .map_err(|e| bad_import(format!("cannot stat source directory: {e}")))?;
    if FileType::from_raw_mode(dstat.st_mode) != FileType::Directory {
        return Err(bad_import("source path must be a directory"));
    }
    if (dstat.st_dev as u64, dstat.st_ino as u64) != (lstat.dev(), lstat.ino()) {
        return Err(bad_import("source directory changed during open"));
    }
    if dstat.st_uid != expected_uid {
        return Err(bad_import("source directory owner uid mismatch"));
    }

    let fflags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut staged = Vec::new();
    for &name in allowlist {
        let fd = match rustix::fs::openat(&dir_fd, name, fflags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => continue,
            Err(Errno::LOOP) => return Err(bad_import(format!("{name} must not be a symlink"))),
            Err(e) => return Err(bad_import(format!("cannot open {name}: {e}"))),
        };
        let st =
            rustix::fs::fstat(&fd).map_err(|e| bad_import(format!("cannot stat {name}: {e}")))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(bad_import(format!("{name} must be a regular file")));
        }
        if st.st_uid != expected_uid {
            return Err(bad_import(format!("{name} owner uid mismatch")));
        }
        if st.st_size < 0 || st.st_size as usize > MAX_CREDENTIAL_FILE_BYTES {
            return Err(too_large(name));
        }
        staged.push((
            name,
            read_bounded(name, fs::File::from(fd), st.st_size as usize)?,
        ));
    }
    Ok(staged)
}

#[cfg(not(unix))]
fn read_allowlisted_files(
    source_home: &Path,
    _lstat: &fs::Metadata,
    allowlist: &[&'static str],
    _expected_uid: u32,
) -> Result<StagedFiles, AccountError> {
    let mut staged = Vec::new();
    for &name in allowlist {
        let path = source_home.join(name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(bad_import(format!("cannot stat {name}: {e}"))),
        };
        if meta.file_type().is_symlink() {
            return Err(bad_import(format!("{name} must not be a symlink")));
        }
        if !meta.is_file() {
            return Err(bad_import(format!("{name} must be a regular file")));
        }
        if meta.len() > MAX_CREDENTIAL_FILE_BYTES as u64 {
            return Err(too_large(name));
        }
        let file =
            fs::File::open(&path).map_err(|e| bad_import(format!("cannot open {name}: {e}")))?;
        staged.push((name, read_bounded(name, file, meta.len() as usize)?));
    }
    Ok(staged)
}

pub(crate) fn stage_detected_credentials(
    state_dir: &Path,
    provider: &str,
    source_home: &Path,
    expected_uid: u32,
) -> Result<StagedCredentials, AccountError> {
    let allowlist = provider_credential_allowlist(provider)
        .ok_or_else(|| bad_import(format!("unsupported import provider {provider:?}")))?;
    let lstat = validate_source_home(state_dir, source_home)?;
    let files = read_allowlisted_files(source_home, &lstat, allowlist, expected_uid)?;
    Ok(StagedCredentials { files })
}

fn validate_dest_home(state_dir: &Path, dest: &Path) -> Result<fs::Metadata, AccountError> {
    validate_normalized_abs(dest, "home_path")?;
    let escape = |reason| AccountError::HomeContainment {
        home: dest.to_path_buf(),
        reason,
    };
    let lstat = fs::symlink_metadata(dest).map_err(|_| escape("isolated home missing"))?;
    if lstat.file_type().is_symlink() || !lstat.is_dir() {
        return Err(escape("isolated home must be a real directory"));
    }
    let canon_dest = fs::canonicalize(dest).map_err(|_| escape("isolated home unresolved"))?;
    let accounts = fs::canonicalize(state_dir)
        .map_err(|_| escape("state_dir unresolved"))?
        .join("accounts");
    if !canon_dest.starts_with(&accounts) || canon_dest == accounts {
        return Err(escape("isolated home outside $STATE_DIR/accounts"));
    }
    Ok(lstat)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
pub(crate) fn write_staged_credentials(
    state_dir: &Path,
    dest_isolated_home: &Path,
    expected_uid: u32,
    staged: &StagedCredentials,
    written: &mut Vec<PathBuf>,
) -> Result<usize, AccountError> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};

    let lstat = validate_dest_home(state_dir, dest_isolated_home)?;
    let escape = |reason| AccountError::HomeContainment {
        home: dest_isolated_home.to_path_buf(),
        reason,
    };
    let dflags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_fd = rustix::fs::open(dest_isolated_home, dflags, Mode::empty())
        .map_err(|_| escape("cannot open isolated home without following links"))?;
    let st = rustix::fs::fstat(&dir_fd).map_err(|_| escape("cannot stat isolated home"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory
        || (st.st_dev as u64, st.st_ino as u64) != (lstat.dev(), lstat.ino())
        || st.st_uid != expected_uid
        || (st.st_mode & 0o077) != 0
    {
        return Err(escape("isolated home failed ownership or 0700 mode check"));
    }
    let wflags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for (name, bytes) in &staged.files {
        let tmp = format!(".{name}.tmp.{}", uuid::Uuid::now_v7());
        let fd = rustix::fs::openat(&dir_fd, tmp.as_str(), wflags, Mode::from_raw_mode(0o600))
            .map_err(|e| bad_import(format!("cannot stage {name}: {e}")))?;
        let step = (|| -> std::io::Result<()> {
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600))?;
            let mut file = fs::File::from(fd);
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            rustix::fs::renameat(&dir_fd, tmp.as_str(), &dir_fd, *name)?;
            Ok(())
        })();
        if let Err(e) = step {
            let _ = rustix::fs::unlinkat(&dir_fd, tmp.as_str(), AtFlags::empty());
            return Err(bad_import(format!("cannot write {name}: {e}")));
        }
        written.push(dest_isolated_home.join(name));
    }
    if !staged.files.is_empty() {
        rustix::fs::fsync(&dir_fd)
            .map_err(|e| bad_import(format!("cannot sync isolated home: {e}")))?;
    }
    Ok(staged.files.len())
}

#[cfg(not(unix))]
pub(crate) fn write_staged_credentials(
    state_dir: &Path,
    dest_isolated_home: &Path,
    _expected_uid: u32,
    staged: &StagedCredentials,
    written: &mut Vec<PathBuf>,
) -> Result<usize, AccountError> {
    let _ = validate_dest_home(state_dir, dest_isolated_home)?;
    for (name, bytes) in &staged.files {
        written.push(crate::ipc::write_private_file(
            dest_isolated_home,
            name,
            bytes,
        )?);
    }
    Ok(staged.files.len())
}

pub fn copy_detected_credentials_non_destructively(
    state_dir: &Path,
    provider: &str,
    dest_isolated_home: &Path,
    source_home: &Path,
) -> Result<usize, AccountError> {
    #[cfg(unix)]
    let expected_uid = rustix::process::geteuid().as_raw();
    #[cfg(not(unix))]
    let expected_uid = 0;

    let staged = stage_detected_credentials(state_dir, provider, source_home, expected_uid)?;
    let mut written = Vec::new();
    let res = write_staged_credentials(
        state_dir,
        dest_isolated_home,
        expected_uid,
        &staged,
        &mut written,
    );
    if res.is_err() {
        for path in &written {
            let _ = fs::remove_file(path);
        }
    }
    res
}
