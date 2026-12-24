// SPDX-License-Identifier: AGPL-3.0-only
//! Non-destructive credential import from a detected CLI home into an isolated account home.

use std::fmt;
use std::fs;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::path::Component;
use std::path::{Path, PathBuf};

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use zeroize::Zeroizing;

use super::accounts::AccountError;
#[cfg(unix)]
use super::accounts::{CASE_INSENSITIVE_PATHS, paths_nest};

pub const MAX_CREDENTIAL_FILE_BYTES: usize = 1024 * 1024;
#[cfg(unix)]
const MAX_ACCOUNT_FILE_BYTES: usize = 16 * 1024 * 1024;
#[cfg(not(unix))]
const UNSUPPORTED_PLATFORM: &str =
    "local credential import cannot be verified as private on this platform";

pub fn provider_credential_allowlist(provider: &str) -> Option<&'static [&'static str]> {
    super::accounts::home_env(provider)?;
    match provider {
        "claude" => Some(&[".credentials.json"]),
        "codex" => Some(&["auth.json"]),
        _ => None,
    }
}

#[cfg(unix)]
type StagedFiles = Vec<(&'static str, Zeroizing<Vec<u8>>)>;

#[doc(hidden)]
pub struct StagedCredentials {
    #[cfg(unix)]
    files: StagedFiles,
}

impl StagedCredentials {
    #[doc(hidden)]
    pub fn credentials(&self) -> Option<&[u8]> {
        #[cfg(unix)]
        return self.files.first().map(|(_, bytes)| bytes.as_slice());
        #[cfg(not(unix))]
        None
    }
}

fn bad_import(reason: impl Into<String>) -> AccountError {
    AccountError::Invalid {
        field: "import_source_path",
        reason: reason.into(),
    }
}

#[cfg(unix)]
fn existing_credentials_error() -> AccountError {
    AccountError::Invalid {
        field: "home_path",
        reason: "isolated home already contains credentials".into(),
    }
}

#[doc(hidden)]
pub fn cleanup_written_files(written: &[PathBuf]) {
    for path in written {
        if let Err(error) = fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "failed to clean up staged credential file");
        }
    }
}

#[cfg(unix)]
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

#[cfg(unix)]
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
    check_inode_disjoint(&lstat, &canon_src, &canon_state)?;
    Ok(lstat)
}

struct KeyMatch(&'static [&'static str]);

impl<'de> Visitor<'de> for KeyMatch {
    type Value = Option<usize>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key")
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Option<usize>, E> {
        Ok(self.0.iter().position(|&k| k == v))
    }
}

impl<'de> DeserializeSeed<'de> for KeyMatch {
    type Value = Option<usize>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Option<usize>, D::Error> {
        d.deserialize_str(self)
    }
}

#[derive(Clone, Copy)]
enum AuthCheck {
    NonEmptyStr,
    Obj(
        &'static [&'static str],
        Option<(&'static [&'static str], bool)>,
        bool,
        bool,
    ),
}

impl<'de> DeserializeSeed<'de> for AuthCheck {
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        match self {
            Self::Obj(_, _, _, true) => d.deserialize_map(self),
            _ => d.deserialize_any(self),
        }
    }
}

macro_rules! skip_val {
    ($($f:ident($($t:ty),*)),*) => {
        $(fn $f<E>(self $(, _: $t)*) -> Result<bool, E> { Ok(false) })*
    };
}

impl<'de> Visitor<'de> for AuthCheck {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a credential JSON value")
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<bool, E> {
        Ok(matches!(self, Self::NonEmptyStr) && !v.trim().is_empty())
    }
    skip_val!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_f64(f64),
        visit_unit(),
        visit_none()
    );
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        let Self::Obj(keys, nested, require_all, _) = self else {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(false);
        };
        let (mut mask, mut nested_ok) = (0u8, false);
        while let Some(slot) = map.next_key_seed(KeyMatch(keys))? {
            match (slot, nested) {
                (Some(0), Some((sub, sub_all))) => {
                    nested_ok = map.next_value_seed(Self::Obj(sub, None, sub_all, false))?;
                }
                (Some(i), _) if map.next_value_seed(Self::NonEmptyStr)? => mask |= 1 << i,
                (Some(i), _) => mask &= !(1 << i),
                (None, _) => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let own_ok = if require_all {
            mask == (1u8 << keys.len()) - 1
        } else {
            mask != 0
        };
        Ok(nested_ok || own_ok)
    }
}

pub fn validate_provider_auth_json(provider: &str, bytes: &[u8]) -> Result<(), &'static str> {
    let (keys, nested, nested_all, missing) = match provider {
        "claude" => (
            &["claudeAiOauth", "accessToken", "apiKey"][..],
            &["accessToken", "refreshToken"][..],
            false,
            "claude credentials lack a non-empty OAuth token or API key",
        ),
        "codex" => (
            &["tokens", "OPENAI_API_KEY"][..],
            &["access_token", "refresh_token", "id_token"][..],
            true,
            "codex auth.json lacks a non-empty OPENAI_API_KEY or complete OAuth tokens",
        ),
        _ => return Err("unsupported credential provider"),
    };
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let valid = AuthCheck::Obj(keys, Some((nested, nested_all)), false, true)
        .deserialize(&mut de)
        .map_err(|_| "credential file must be a valid JSON object")?;
    de.end()
        .map_err(|_| "credential file contains trailing data")?;
    if valid { Ok(()) } else { Err(missing) }
}

/// Opens a CLI home that is a real directory of `expected_uid`, never through a symlink.
#[cfg(unix)]
fn open_owned_dir(
    home: &Path,
    expected_uid: u32,
) -> Result<(rustix::fd::OwnedFd, rustix::fs::Stat), AccountError> {
    use rustix::fs::{FileType, Mode, OFlags};
    use rustix::io::Errno;

    let dflags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let dir_fd = rustix::fs::open(home, dflags, Mode::empty()).map_err(|e| match e {
        Errno::LOOP => bad_import("source directory must not be a symlink"),
        other => bad_import(format!("cannot open source directory: {other}")),
    })?;
    let dstat = rustix::fs::fstat(&dir_fd)
        .map_err(|e| bad_import(format!("cannot stat source directory: {e}")))?;
    if FileType::from_raw_mode(dstat.st_mode) != FileType::Directory {
        return Err(bad_import("source path must be a directory"));
    }
    if dstat.st_uid != expected_uid {
        return Err(bad_import("source directory owner uid mismatch"));
    }
    Ok((dir_fd, dstat))
}

/// Reads a regular file of `expected_uid` up to `max` bytes, never through a symlink; `None` when it does not exist.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn read_owned_file(
    dir_fd: impl rustix::fd::AsFd,
    path: &Path,
    name: &str,
    expected_uid: u32,
    max: usize,
) -> Result<Option<Zeroizing<Vec<u8>>>, AccountError> {
    use rustix::fs::{FileType, Mode, OFlags};
    use rustix::io::Errno;

    let fflags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let fd = match rustix::fs::openat(dir_fd, path, fflags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(bad_import(format!("{name} must not be a symlink"))),
        Err(e) => return Err(bad_import(format!("cannot open {name}: {e}"))),
    };
    let st = rustix::fs::fstat(&fd).map_err(|e| bad_import(format!("cannot stat {name}: {e}")))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(bad_import(format!("{name} must be a regular file")));
    }
    if st.st_uid != expected_uid {
        return Err(bad_import(format!("{name} owner uid mismatch")));
    }
    let too_big = || bad_import(format!("{name} exceeds {max} bytes"));
    if st.st_size < 0 || st.st_size as usize > max {
        return Err(too_big());
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(st.st_size as usize + 1));
    fs::File::from(fd)
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| bad_import(format!("cannot read {name}: {e}")))?;
    if bytes.len() > max {
        return Err(too_big());
    }
    Ok(Some(bytes))
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn read_allowlisted_files(
    provider: &str,
    source_home: &Path,
    lstat: &fs::Metadata,
    allowlist: &[&'static str],
    expected_uid: u32,
) -> Result<StagedFiles, AccountError> {
    let (dir_fd, dstat) = open_owned_dir(source_home, expected_uid)?;
    if (dstat.st_dev as u64, dstat.st_ino as u64) != (lstat.dev(), lstat.ino()) {
        return Err(bad_import("source directory changed during open"));
    }
    let mut staged = Vec::new();
    for &name in allowlist {
        let max = MAX_CREDENTIAL_FILE_BYTES;
        let Some(bytes) = read_owned_file(&dir_fd, Path::new(name), name, expected_uid, max)?
        else {
            continue;
        };
        validate_provider_auth_json(provider, &bytes)
            .map_err(|reason| bad_import(format!("{name}: {reason}")))?;
        staged.push((name, bytes));
    }
    Ok(staged)
}

/// The credentials a CLI left in `home`, under the import's own read rules; `None` when there are none.
#[cfg(unix)]
pub(crate) fn read_home_credentials(
    provider: &str,
    home: &Path,
    expected_uid: u32,
) -> Result<Option<Zeroizing<Vec<u8>>>, AccountError> {
    let Some(names) = provider_credential_allowlist(provider) else {
        return Ok(None);
    };
    let (dir_fd, _) = open_owned_dir(home, expected_uid)?;
    for &name in names {
        let max = MAX_CREDENTIAL_FILE_BYTES;
        let found = read_owned_file(&dir_fd, Path::new(name), name, expected_uid, max)?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

#[cfg(not(unix))]
pub(crate) fn read_home_credentials(
    _: &str,
    _: &Path,
    _: u32,
) -> Result<Option<Zeroizing<Vec<u8>>>, AccountError> {
    Err(bad_import(UNSUPPORTED_PLATFORM))
}

/// Claude's account file, which also holds its whole project history; read to identify a login, never copied.
#[cfg(unix)]
pub(crate) fn read_account_file(
    path: &Path,
    expected_uid: u32,
) -> Result<Option<Zeroizing<Vec<u8>>>, AccountError> {
    let max = MAX_ACCOUNT_FILE_BYTES;
    read_owned_file(rustix::fs::CWD, path, "the account file", expected_uid, max)
}

#[cfg(not(unix))]
pub(crate) fn read_account_file(
    _: &Path,
    _: u32,
) -> Result<Option<Zeroizing<Vec<u8>>>, AccountError> {
    Err(bad_import(UNSUPPORTED_PLATFORM))
}

#[cfg(unix)]
#[doc(hidden)]
pub fn stage_detected_credentials(
    state_dir: &Path,
    provider: &str,
    source_home: &Path,
    expected_uid: u32,
) -> Result<StagedCredentials, AccountError> {
    let allowlist = provider_credential_allowlist(provider).ok_or_else(|| {
        bad_import("provider runtime does not yet support isolated local credential import")
    })?;
    let lstat = validate_source_home(state_dir, source_home)?;
    let files = read_allowlisted_files(provider, source_home, &lstat, allowlist, expected_uid)?;
    if files.is_empty() {
        return Err(bad_import("no usable credentials found in source home"));
    }
    Ok(StagedCredentials { files })
}

#[cfg(not(unix))]
#[doc(hidden)]
pub fn stage_detected_credentials(
    _: &Path,
    _: &str,
    _: &Path,
    _: u32,
) -> Result<StagedCredentials, AccountError> {
    Err(bad_import(UNSUPPORTED_PLATFORM))
}

#[cfg(unix)]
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
fn unlink_temp_logged(dir_fd: &rustix::fd::OwnedFd, dest: &Path, tmp: &str) {
    if let Err(error) = rustix::fs::unlinkat(dir_fd, tmp, rustix::fs::AtFlags::empty())
        && error != rustix::io::Errno::NOENT
    {
        tracing::warn!(path = %dest.join(tmp).display(), %error, "failed to remove temp credential file");
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
#[doc(hidden)]
pub fn write_staged_credentials(
    state_dir: &Path,
    dest_isolated_home: &Path,
    expected_uid: u32,
    staged: &StagedCredentials,
    written: &mut Vec<PathBuf>,
) -> Result<usize, AccountError> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    if staged.files.is_empty() {
        return Err(bad_import("no usable credentials found in source home"));
    }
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
    for (name, _) in &staged.files {
        match rustix::fs::statat(&dir_fd, *name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            Ok(_) => return Err(existing_credentials_error()),
            Err(error) => {
                return Err(AccountError::Invalid {
                    field: "home_path",
                    reason: format!("cannot inspect isolated home for {name}: {error}"),
                });
            }
        }
    }
    let wflags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for (name, bytes) in &staged.files {
        let tmp = format!(".{name}.tmp.{}", uuid::Uuid::now_v7());
        let fd = rustix::fs::openat(&dir_fd, tmp.as_str(), wflags, Mode::from_raw_mode(0o600))
            .map_err(|e| bad_import(format!("cannot stage {name}: {e}")))?;
        let write_res = (|| -> std::io::Result<()> {
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600))?;
            let mut file = fs::File::from(fd);
            file.write_all(bytes)?;
            file.sync_all()
        })();
        if let Err(error) = write_res {
            unlink_temp_logged(&dir_fd, dest_isolated_home, &tmp);
            return Err(bad_import(format!("cannot write {name}: {error}")));
        }
        if let Err(error) =
            rustix::fs::linkat(&dir_fd, tmp.as_str(), &dir_fd, *name, AtFlags::empty())
        {
            unlink_temp_logged(&dir_fd, dest_isolated_home, &tmp);
            return Err(if error == Errno::EXIST {
                existing_credentials_error()
            } else {
                bad_import(format!("cannot publish {name}: {error}"))
            });
        }
        written.push(dest_isolated_home.join(name));
        if let Err(error) = rustix::fs::unlinkat(&dir_fd, tmp.as_str(), AtFlags::empty()) {
            tracing::warn!(path = %dest_isolated_home.join(&tmp).display(), %error, "failed to remove temp credential file");
            return Err(bad_import(format!("cannot finalize {name}: {error}")));
        }
    }
    rustix::fs::fsync(&dir_fd)
        .map_err(|e| bad_import(format!("cannot sync isolated home: {e}")))?;
    Ok(staged.files.len())
}

#[cfg(not(unix))]
#[doc(hidden)]
pub fn write_staged_credentials(
    _: &Path,
    dest: &Path,
    _: u32,
    _: &StagedCredentials,
    _: &mut Vec<PathBuf>,
) -> Result<usize, AccountError> {
    Err(AccountError::HomeContainment {
        home: dest.to_path_buf(),
        reason: "cannot be verified as private on this platform",
    })
}

#[cfg(unix)]
pub fn copy_detected_credentials_non_destructively(
    state_dir: &Path,
    provider: &str,
    dest_isolated_home: &Path,
    source_home: &Path,
) -> Result<usize, AccountError> {
    let uid = rustix::process::geteuid().as_raw();
    let staged = stage_detected_credentials(state_dir, provider, source_home, uid)?;
    let mut written = Vec::new();
    let res = write_staged_credentials(state_dir, dest_isolated_home, uid, &staged, &mut written);
    if res.is_err() {
        cleanup_written_files(&written);
    }
    res
}

#[cfg(not(unix))]
pub fn copy_detected_credentials_non_destructively(
    _: &Path,
    _: &str,
    _: &Path,
    _: &Path,
) -> Result<usize, AccountError> {
    Err(bad_import(UNSUPPORTED_PLATFORM))
}
