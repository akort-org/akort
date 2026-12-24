use std::path::{Path, PathBuf};

use akort_proto::v1;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, invalid, not_found, unsupported};
use crate::storage::{Accepted, Decision, Tx, read_meta, set_meta};

/// Local-IPC RPCs still unimplemented; `tests/rpc_matrix.rs` and `tests/grpc_smoke.rs` assert against it.
pub const PENDING_RPCS: &[&str] = &[];
pub const BRIDGE_TOKEN_FILE: &str = "bridge.token";
pub const DEFAULT_BRIDGE_TTL_SECS: u64 = 30 * 24 * 60 * 60;
pub const MAX_BRIDGE_TTL_SECS: u64 = 365 * 24 * 60 * 60;
pub const BRIDGE_TOKEN_META_PREFIX: &str = "bridge.token.";
const BRIDGE_PENDING_PREFIX: &str = ".bridge.token.pending.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEndpoint {
    #[cfg(unix)]
    UnixSocket(PathBuf),
    #[cfg(windows)]
    NamedPipe(String),
    #[cfg(not(any(unix, windows)))]
    Unsupported,
}

pub fn default_local_endpoint(state_dir: &Path) -> Result<LocalEndpoint, DaemonError> {
    #[cfg(unix)]
    {
        Ok(LocalEndpoint::UnixSocket(
            state_dir.join(crate::daemon::UNIX_SOCKET_FILE),
        ))
    }
    #[cfg(windows)]
    {
        let _ = state_dir;
        let sid = current_user_sid()?;
        Ok(LocalEndpoint::NamedPipe(windows_pipe_name_for_sid(&sid)?))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = state_dir;
        Ok(LocalEndpoint::Unsupported)
    }
}

pub fn bridge_token_path(state_dir: &Path) -> PathBuf {
    state_dir.join(BRIDGE_TOKEN_FILE)
}

/// A single path component, so every private-file operation stays inside the verified directory.
fn validate_private_file_name(name: &str) -> Result<&str, DaemonError> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(DaemonError::Invalid(format!(
            "private file name {name:?} must be a single path component"
        )));
    }
    #[cfg(windows)]
    validate_windows_state_dir_component(name)?;
    Ok(name)
}

/// Rejects a Windows path component Win32 could resolve differently as a leaf than as an interior component.
#[cfg(any(windows, test))]
fn validate_windows_state_dir_component(component: &str) -> Result<(), DaemonError> {
    let reject = |why: &str| {
        Err(DaemonError::Invalid(format!(
            "state directory component {component:?} {why}"
        )))
    };
    if component.is_empty() || component == "." || component == ".." {
        return reject("must be a named directory");
    }
    if component.ends_with([' ', '.']) {
        return reject("must not end with a space or dot, which Win32 trims");
    }
    if component.chars().any(|c| {
        c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return reject("must not contain control characters or any of <>:\"/\\|?*");
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|port| {
            let mut chars = port.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³'))
                && chars.next().is_none()
        });
    if device {
        return reject("names a reserved DOS device");
    }
    Ok(())
}

/// Creates `dir` (0700 on Unix, a protected current-user DACL on Windows) or verifies an existing one is private.
pub fn ensure_private_dir(dir: &Path) -> Result<(), DaemonError> {
    open_verified_state_dir(dir).map(drop)
}

/// A verified private directory held open so it cannot be swapped: an fd on Unix, a no-delete-share handle on Windows.
#[cfg(unix)]
pub(crate) struct VerifiedDir(rustix::fd::OwnedFd);

#[cfg(unix)]
impl rustix::fd::AsFd for VerifiedDir {
    fn as_fd(&self) -> rustix::fd::BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// A verified private directory held open so it cannot be swapped: an fd on Unix, a no-delete-share handle on Windows.
#[cfg(windows)]
pub(crate) struct VerifiedDir {
    _handle: std::os::windows::io::OwnedHandle,
    canonical_path: PathBuf,
}

#[cfg(not(any(unix, windows)))]
pub(crate) struct VerifiedDir(PathBuf);

#[cfg(not(unix))]
impl VerifiedDir {
    /// The pinned directory's path; on Windows the `\\?\` path of the open handle, which Win32 never re-normalizes.
    pub(crate) fn path(&self) -> &Path {
        #[cfg(windows)]
        {
            &self.canonical_path
        }
        #[cfg(not(windows))]
        {
            &self.0
        }
    }
}

/// Opens `dir`, creating missing components privately, after verifying it and every ancestor is trusted.
pub(crate) fn open_verified_state_dir(dir: &Path) -> Result<VerifiedDir, DaemonError> {
    #[cfg(unix)]
    {
        open_verified_unix_dir(dir)
    }
    #[cfg(windows)]
    {
        open_verified_windows_dir(dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir_all(dir)?;
        Ok(VerifiedDir(dir.to_path_buf()))
    }
}

/// Opens or creates the owner-only `dir/filename` without following links and without truncating it.
pub(crate) fn open_private_lock_file(
    dir: &Path,
    filename: &str,
) -> Result<std::fs::File, DaemonError> {
    let filename = validate_private_file_name(filename)?;
    let not_regular = || {
        DaemonError::Invalid(format!(
            "lock file {} must be a regular file owned by the current user",
            dir.join(filename).display()
        ))
    };
    #[cfg(unix)]
    {
        use rustix::fs::{FileType, Mode, OFlags};
        use rustix::io::Errno;
        let dir_fd = open_verified_unix_dir(dir)?;
        let fd = rustix::fs::openat(
            &dir_fd,
            filename,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|error| match error {
            Errno::LOOP | Errno::ISDIR | Errno::NXIO => not_regular(),
            other => std::io::Error::from(other).into(),
        })?;
        let stat = rustix::fs::fstat(&fd).map_err(std::io::Error::from)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || rustix::process::Uid::from_raw(stat.st_uid) != rustix::process::geteuid()
        {
            return Err(not_regular());
        }
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600)).map_err(std::io::Error::from)?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        let pin = open_verified_windows_dir(dir)?;
        let security =
            win::ProtectedSecurity::from_sddl(&windows_pipe_sddl_for_sid(&current_user_sid()?)?)?;
        let file = win::open_lock_file(&pin.path().join(filename), &security)?;
        if win::attributes(file.as_handle())? & (win::REPARSE_POINT | win::DIRECTORY) != 0 {
            return Err(not_regular());
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = not_regular;
        std::fs::create_dir_all(dir)?;
        Ok(std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(filename))?)
    }
}

/// Writes `dir/filename` atomically: an exclusive owner-only temp file, `sync_all`, then rename over the target.
pub fn write_private_file(
    dir: &Path,
    filename: &str,
    contents: &[u8],
) -> Result<PathBuf, DaemonError> {
    use std::io::Write;
    let filename = validate_private_file_name(filename)?;
    let tmp = format!(".{filename}.tmp.{}", uuid::Uuid::now_v7());
    #[cfg(unix)]
    {
        use rustix::fs::{AtFlags, Mode, OFlags};
        let dir_fd = open_verified_unix_dir(dir)?;
        let fd = rustix::fs::openat(
            &dir_fd,
            tmp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(std::io::Error::from)?;
        let written = (|| -> std::io::Result<()> {
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600))?;
            let mut file = std::fs::File::from(fd);
            file.write_all(contents)?;
            file.sync_all()?;
            drop(file);
            rustix::fs::renameat(&dir_fd, tmp.as_str(), &dir_fd, filename)?;
            Ok(())
        })();
        if let Err(error) = written {
            let _ = rustix::fs::unlinkat(&dir_fd, tmp.as_str(), AtFlags::empty());
            return Err(error.into());
        }
        rustix::fs::fsync(&dir_fd).map_err(std::io::Error::from)?;
    }
    #[cfg(windows)]
    {
        let pin = open_verified_windows_dir(dir)?;
        let security =
            win::ProtectedSecurity::from_sddl(&windows_pipe_sddl_for_sid(&current_user_sid()?)?)?;
        let tmp = pin.path().join(&tmp);
        let written = (|| -> std::io::Result<()> {
            let mut file = win::create_new_file(&tmp, &security)?;
            file.write_all(contents)?;
            file.sync_all()?;
            drop(file);
            win::move_replace(&tmp, &pin.path().join(filename))
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(&tmp);
        let written = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(contents)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, dir.join(filename))
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
    }
    Ok(dir.join(filename))
}

/// Opens `dir` as an fd after checking every ancestor is trusted; creates missing components 0700.
/// An ancestor is trusted when owned by root or the euid and not group/world-writable unless sticky;
/// a symlinked ancestor must be so owned and its resolved target must pass the same checks.
#[cfg(unix)]
fn open_verified_unix_dir(dir: &Path) -> Result<VerifiedDir, DaemonError> {
    use std::path::Component;

    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    use rustix::process::{Uid, geteuid};

    let euid = geteuid();
    let absolute = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    if absolute
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(DaemonError::Invalid(format!(
            "private directory {} must not contain `..`",
            dir.display()
        )));
    }
    let mut prefix = PathBuf::new();
    let mut components = absolute.components().peekable();
    while let Some(component) = components.next() {
        prefix.push(component);
        let leaf = components.peek().is_none();
        match std::fs::symlink_metadata(&prefix) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match rustix::fs::mkdir(&prefix, Mode::from_raw_mode(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(std::io::Error::from(error).into()),
                }
                if !leaf {
                    verify_trusted_ancestor(&prefix, euid)?;
                }
            }
            Err(error) => return Err(error.into()),
            Ok(_) if leaf => {}
            Ok(_) => verify_trusted_ancestor(&prefix, euid)?,
        }
    }
    let fd = rustix::fs::open(
        &absolute,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| match error {
        Errno::LOOP | Errno::NOTDIR | Errno::MLINK => DaemonError::Invalid(format!(
            "private directory {} must be a real directory, not a symlink",
            dir.display()
        )),
        other => std::io::Error::from(other).into(),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(std::io::Error::from)?;
    if Uid::from_raw(stat.st_uid) != euid {
        return Err(DaemonError::Invalid(format!(
            "private directory {} is owned by uid {}, not the current user",
            dir.display(),
            stat.st_uid
        )));
    }
    if stat.st_mode & 0o022 != 0 {
        return Err(DaemonError::Invalid(format!(
            "state directory {} must not be group- or world-writable",
            dir.display()
        )));
    }
    rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(std::io::Error::from)?;
    Ok(VerifiedDir(fd))
}

#[cfg(unix)]
fn verify_trusted_ancestor(path: &Path, euid: rustix::process::Uid) -> Result<(), DaemonError> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_symlink() {
        return verify_trusted_dir(path, &meta, euid);
    }
    if !trusted_owner(&meta, euid) {
        return Err(DaemonError::Invalid(format!(
            "untrusted symlink {} in the private directory path",
            path.display()
        )));
    }
    let target = std::fs::canonicalize(path)?;
    for ancestor in target.ancestors() {
        verify_trusted_dir(ancestor, &std::fs::symlink_metadata(ancestor)?, euid)?;
    }
    Ok(())
}

#[cfg(unix)]
fn trusted_owner(meta: &std::fs::Metadata, euid: rustix::process::Uid) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == 0 || meta.uid() == euid.as_raw()
}

#[cfg(unix)]
fn verify_trusted_dir(
    path: &Path,
    meta: &std::fs::Metadata,
    euid: rustix::process::Uid,
) -> Result<(), DaemonError> {
    use std::os::unix::fs::MetadataExt;
    let mode = meta.mode();
    let reason = if !meta.is_dir() {
        "is not a directory"
    } else if !trusted_owner(meta, euid) {
        "is owned by another user"
    } else if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        "is group/world-writable without the sticky bit"
    } else {
        return Ok(());
    };
    Err(DaemonError::Invalid(format!(
        "private directory ancestor {} {reason}",
        path.display()
    )))
}

/// Binds the owner UDS in a verified 0700 parent: verified stale sockets are replaced, anything else refused, 0600 socket.
#[cfg(unix)]
pub async fn bind_local_uds(path: &Path) -> Result<tokio::net::UnixListener, DaemonError> {
    use rustix::fs::{AtFlags, FileType, Mode};
    use rustix::io::Errno;

    let (Some(parent), Some(name)) = (
        path.parent().filter(|p| !p.as_os_str().is_empty()),
        path.file_name(),
    ) else {
        return Err(DaemonError::Invalid(format!(
            "unix socket path {} needs a parent directory and a file name",
            path.display()
        )));
    };
    let dir_fd = open_verified_unix_dir(parent)?;
    let socket_id = |stat: &rustix::fs::Stat| {
        (FileType::from_raw_mode(stat.st_mode) == FileType::Socket)
            .then_some((stat.st_dev, stat.st_ino))
    };
    match rustix::fs::statat(&dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            let Some(stale) = socket_id(&stat) else {
                return Err(DaemonError::Invalid(format!(
                    "refusing to replace non-socket path {}",
                    path.display()
                )));
            };
            match tokio::net::UnixStream::connect(path).await {
                Ok(_) => {
                    return Err(DaemonError::Invalid(format!(
                        "unix socket {} is already active",
                        path.display()
                    )));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    match rustix::fs::statat(&dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(again) if socket_id(&again) == Some(stale) => {
                            rustix::fs::unlinkat(&dir_fd, name, AtFlags::empty())
                                .map_err(std::io::Error::from)?;
                        }
                        Ok(_) => {
                            return Err(DaemonError::Invalid(format!(
                                "unix socket {} changed while being replaced",
                                path.display()
                            )));
                        }
                        Err(Errno::NOENT) => {}
                        Err(error) => return Err(std::io::Error::from(error).into()),
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(Errno::NOENT) => {}
        Err(error) => return Err(std::io::Error::from(error).into()),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    if let Err(error) =
        rustix::fs::chmodat(&dir_fd, name, Mode::from_raw_mode(0o600), AtFlags::empty())
    {
        drop(listener);
        let _ = rustix::fs::unlinkat(&dir_fd, name, AtFlags::empty());
        return Err(std::io::Error::from(error).into());
    }
    Ok(listener)
}

/// MS-DTYP §2.4.2.1 SID `S-1-<authority>-<sub>{1,15}`: authority is a canonical `u32` or `0x` + 12 hex digits >= 2^32.
pub fn validate_windows_sid(sid: &str) -> Result<&str, DaemonError> {
    fn canonical_u32(part: &str) -> bool {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
            && part.parse::<u32>().is_ok()
    }
    let valid = sid.strip_prefix("S-1-").is_some_and(|rest| {
        let mut parts = rest.split('-');
        let authority = parts.next().unwrap_or_default();
        let authority_ok = match authority.strip_prefix("0x") {
            Some(hex) => {
                hex.len() == 12
                    && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    && u64::from_str_radix(hex, 16).is_ok_and(|value| value > u64::from(u32::MAX))
            }
            None => canonical_u32(authority),
        };
        let subs: Vec<&str> = parts.collect();
        authority_ok && (1..=15).contains(&subs.len()) && subs.iter().all(|sub| canonical_u32(sub))
    });
    if valid {
        Ok(sid)
    } else {
        Err(DaemonError::Invalid(format!(
            "malformed Windows SID {sid:?}"
        )))
    }
}

pub fn windows_pipe_name_for_sid(sid: &str) -> Result<String, DaemonError> {
    Ok(format!(r"\\.\pipe\akortd-{}", validate_windows_sid(sid)?))
}

/// Protected DACL granting GENERIC_ALL to `sid` alone; used for the owner pipe, state dir and credential files.
pub fn windows_pipe_sddl_for_sid(sid: &str) -> Result<String, DaemonError> {
    Ok(format!("D:P(A;;GA;;;{})", validate_windows_sid(sid)?))
}

#[cfg(any(windows, test))]
const SYSTEM_SID: &str = "S-1-5-18";
#[cfg(any(windows, test))]
const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
#[cfg(any(windows, test))]
const TRUSTED_INSTALLER_SID: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
#[cfg(any(windows, test))]
const CREATOR_OWNER_SID: &str = "S-1-3-0";
/// FILE_ADD_FILE (FILE_WRITE_DATA) | FILE_DELETE_CHILD | FILE_WRITE_ATTRIBUTES | DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_WRITE | GENERIC_ALL:
/// rights that can replace an entry or attach a reparse point on an empty directory (MS-FSA §2.1.5.9.16).
#[cfg(any(windows, test))]
const ANCESTOR_REPLACE_RIGHTS: u32 = 0x0000_0002
    | 0x0000_0040
    | 0x0000_0100
    | 0x0001_0000
    | 0x0004_0000
    | 0x0008_0000
    | 0x4000_0000
    | 0x1000_0000;
/// Replace/reparse rights plus FILE_ADD_SUBDIRECTORY.
#[cfg(any(windows, test))]
const DIR_WRITE_RIGHTS: u32 = ANCESTOR_REPLACE_RIGHTS | 0x0000_0004;

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum DirAce {
    Allow {
        sid: String,
        mask: u32,
    },
    Deny,
    /// Applies only to children created later, never to the directory itself.
    InheritOnly,
    Other(u8),
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirRole {
    Leaf,
    Ancestor,
}

/// Leaf: owned and writable only by trusted principals; ancestor: no untrusted replace rights (adds are owner-checked below).
#[cfg(any(windows, test))]
fn check_dir_acl(
    owner: &str,
    dacl: Option<&[DirAce]>,
    me: &str,
    role: DirRole,
) -> Result<(), String> {
    let (owners, writers, rights): (&[&str], &[&str], u32) = match role {
        DirRole::Leaf => (
            &[me],
            &[me, SYSTEM_SID, ADMINISTRATORS_SID],
            DIR_WRITE_RIGHTS,
        ),
        DirRole::Ancestor => (
            &[me, SYSTEM_SID, ADMINISTRATORS_SID, TRUSTED_INSTALLER_SID],
            &[
                me,
                SYSTEM_SID,
                ADMINISTRATORS_SID,
                TRUSTED_INSTALLER_SID,
                CREATOR_OWNER_SID,
            ],
            ANCESTOR_REPLACE_RIGHTS,
        ),
    };
    if !owners.contains(&owner) {
        return Err(format!("is owned by untrusted {owner}"));
    }
    let Some(aces) = dacl else {
        return Err("has a NULL DACL granting everyone full access".into());
    };
    for ace in aces {
        match ace {
            DirAce::Allow { sid, mask }
                if mask & rights != 0 && !writers.contains(&sid.as_str()) =>
            {
                return Err(format!("grants write access ({mask:#x}) to {sid}"));
            }
            DirAce::Other(kind) => return Err(format!("has an unsupported ACE type {kind}")),
            DirAce::Allow { .. } | DirAce::Deny | DirAce::InheritOnly => {}
        }
    }
    Ok(())
}

/// Walks `dir` from the volume root by handle, refusing reparse points and untrusted ACLs, and pins the leaf.
#[cfg(windows)]
fn open_verified_windows_dir(dir: &Path) -> Result<VerifiedDir, DaemonError> {
    use std::path::{Component, Prefix};
    let ambiguous = || {
        DaemonError::Invalid(format!(
            "private directory {} must be an absolute drive or UNC path without `.`, `..` or `\\\\?\\`/`\\\\.\\` prefixes",
            dir.display()
        ))
    };
    if !dir.is_absolute() {
        return Err(ambiguous());
    }
    for component in dir.components() {
        match component {
            Component::Prefix(prefix)
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(..)) => {}
            Component::RootDir => {}
            Component::Normal(name) => {
                validate_windows_state_dir_component(name.to_str().ok_or_else(ambiguous)?)?;
            }
            Component::Prefix(_) | Component::CurDir | Component::ParentDir => {
                return Err(ambiguous());
            }
        }
    }
    let me = current_user_sid()?;
    let security = win::ProtectedSecurity::from_sddl(&windows_pipe_sddl_for_sid(&me)?)?;
    // Keep every checked ancestor pinned (FILE_TRAVERSE without FILE_SHARE_DELETE) while stepping
    // into its child via its handle-derived `\\?\` verbatim path, so no ancestor can move between steps
    // and 8.3 aliases / case-sensitive NTFS directories stay exact without string folding.
    let mut pinned_ancestors = Vec::new();
    let mut current_path = PathBuf::new();
    let mut components = dir.components().peekable();
    while let Some(component) = components.next() {
        current_path.push(component);
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        let role = if components.peek().is_none() {
            DirRole::Leaf
        } else {
            DirRole::Ancestor
        };
        let handle = match win::open_dir(&current_path) {
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && matches!(component, Component::Normal(_)) =>
            {
                win::create_dir(&current_path, &security)?;
                win::open_dir(&current_path)?
            }
            opened => opened?,
        };
        let refuse = |reason: String| {
            DaemonError::Invalid(format!(
                "private directory {} {reason}",
                current_path.display()
            ))
        };
        let attributes = win::attributes(std::os::windows::io::AsHandle::as_handle(&handle))?;
        if attributes & win::REPARSE_POINT != 0 {
            return Err(refuse(
                "is a symlink, junction or other reparse point".into(),
            ));
        }
        if attributes & win::DIRECTORY == 0 {
            return Err(refuse("is not a directory".into()));
        }
        let found = win::handle_security(&handle)?;
        check_dir_acl(&found.owner, found.dacl.as_deref(), &me, role).map_err(refuse)?;
        let canonical_path =
            win::final_path_by_handle(std::os::windows::io::AsHandle::as_handle(&handle))?;
        if matches!(component, Component::RootDir)
            && !is_windows_volume_root_canonical(&canonical_path)
        {
            return Err(refuse(format!(
                "resolved to redirected root {} instead of a physical volume root",
                canonical_path.display()
            )));
        }
        if role == DirRole::Leaf {
            return Ok(VerifiedDir {
                _handle: handle,
                canonical_path,
            });
        }
        current_path = canonical_path;
        pinned_ancestors.push(handle);
    }
    Err(DaemonError::Invalid(format!(
        "private directory {} has no directory component",
        dir.display()
    )))
}

/// Returns true only when `GetFinalPathNameByHandleW` resolved a root open to an unredirected
/// volume root (`\\?\X:\`) or share root (`\\?\UNC\server\share[\]`), rejecting `SUBST` subdirectories.
#[cfg(any(windows, test))]
fn is_windows_volume_root_canonical(canonical: &Path) -> bool {
    let Some(text) = canonical.to_str() else {
        return false;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        let rest = rest.strip_suffix('\\').unwrap_or(rest);
        let mut parts = rest.split('\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        !server.is_empty() && !share.is_empty() && parts.next().is_none()
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
    } else {
        false
    }
}

/// Re-arming accept stream: a fatal accept error ends it (`None`) and is reported once on the error channel.
#[cfg(any(windows, test))]
pub struct AcceptStream<L, T> {
    state: IncomingState<L, T>,
    rearm: fn(L) -> AcceptFuture<L, T>,
    fatal_tx: Option<tokio::sync::oneshot::Sender<std::io::Error>>,
}

#[cfg(any(windows, test))]
pub type AcceptFuture<L, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = (L, std::io::Result<T>)> + Send>>;

#[cfg(any(windows, test))]
enum IncomingState<L, T> {
    Accepting(AcceptFuture<L, T>),
    Terminated,
}

#[cfg(any(windows, test))]
impl<L, T> AcceptStream<L, T> {
    fn new(
        listener: L,
        rearm: fn(L) -> AcceptFuture<L, T>,
    ) -> (Self, tokio::sync::oneshot::Receiver<std::io::Error>) {
        let (fatal_tx, fatal_rx) = tokio::sync::oneshot::channel();
        let stream = Self {
            state: IncomingState::Accepting(rearm(listener)),
            rearm,
            fatal_tx: Some(fatal_tx),
        };
        (stream, fatal_rx)
    }
}

#[cfg(any(windows, test))]
impl<L, T> tokio_stream::Stream for AcceptStream<L, T> {
    type Item = std::io::Result<T>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        let this = self.get_mut();
        let IncomingState::Accepting(accepting) = &mut this.state else {
            return Poll::Ready(None);
        };
        let (listener, accepted) = std::task::ready!(accepting.as_mut().poll(cx));
        match accepted {
            Ok(io) => {
                this.state = IncomingState::Accepting((this.rearm)(listener));
                Poll::Ready(Some(Ok(io)))
            }
            Err(error) => {
                this.state = IncomingState::Terminated;
                drop(listener);
                if let Some(fatal_tx) = this.fatal_tx.take() {
                    let _ = fatal_tx.send(error);
                }
                Poll::Ready(None)
            }
        }
    }
}

#[cfg(windows)]
pub use self::named_pipe::{NamedPipeIncoming, NamedPipeIo, NamedPipeListener};
#[cfg(windows)]
pub(crate) use self::win::create_pipe_instance;
#[cfg(windows)]
pub use self::win::current_user_sid;
#[cfg(windows)]
pub(crate) use self::win::{final_path_by_handle, move_replace};

/// Minimal Win32 FFI wrappers; each `unsafe` is scoped to one call with its own SAFETY note.
#[cfg(windows)]
mod win {
    use std::ffi::{OsString, c_void};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetTokenInformation,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_OPENED,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
        GetFileInformationByHandle, GetFinalPathNameByHandleW, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL,
        VOLUME_NAME_DOS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::DirAce;
    use crate::error::DaemonError;

    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    const INHERIT_ONLY_ACE: u8 = 0x08;
    pub(super) const REPARSE_POINT: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
    pub(super) const DIRECTORY: u32 = FILE_ATTRIBUTE_DIRECTORY;

    /// Takes ownership of a handle from a successful Win32 open call.
    #[allow(unsafe_code)]
    fn owned(handle: HANDLE, what: &str) -> io::Result<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(last_error(what));
        }
        // SAFETY: `handle` is a fresh, valid handle owned by no one else, so it is closed exactly once.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    struct LocalGuard(*mut c_void);

    impl Drop for LocalGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: the pointer was LocalAlloc'd by a successful Win32 call and is freed exactly once.
            unsafe { LocalFree(self.0) };
        }
    }

    fn last_error(what: &str) -> io::Error {
        let error = io::Error::last_os_error();
        io::Error::new(error.kind(), format!("{what}: {error}"))
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn current_user_sid() -> Result<String, DaemonError> {
        Ok(token_user_sid(&open_current_process_token()?)?)
    }

    #[allow(unsafe_code)]
    fn open_current_process_token() -> io::Result<OwnedHandle> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo-handle; `token` is a valid out-pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(last_error("OpenProcessToken"));
        }
        owned(token, "OpenProcessToken")
    }

    #[allow(unsafe_code)]
    fn token_user_sid(token: &OwnedHandle) -> io::Result<String> {
        let token = token.as_raw_handle();
        let mut len = 0u32;
        // SAFETY: a null buffer with length 0 only queries the required size into `len`.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
        if len == 0 {
            return Err(last_error("GetTokenInformation(size)"));
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` is 8-aligned and at least `len` bytes, as TOKEN_USER requires.
        if unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) }
            == 0
        {
            return Err(last_error("GetTokenInformation(TokenUser)"));
        }
        // SAFETY: the call above filled `buf` with a TOKEN_USER whose SID points into `buf`.
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: `sid` stays valid while `buf` lives.
        unsafe { sid_to_string(sid) }
    }

    /// # Safety
    /// `sid` must point to a valid SID for the duration of the call.
    #[allow(unsafe_code)]
    unsafe fn sid_to_string(sid: PSID) -> io::Result<String> {
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: the caller guarantees `sid`; `text` is a valid out-pointer.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(last_error("ConvertSidToStringSidW"));
        }
        let _text = LocalGuard(text.cast());
        // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 string.
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `len` code units precede the NUL terminator.
        let units = unsafe { std::slice::from_raw_parts(text, len) };
        String::from_utf16(units)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "SID string is not UTF-16"))
    }

    /// SECURITY_ATTRIBUTES backed by a LocalAlloc'd descriptor parsed from SDDL.
    pub(super) struct ProtectedSecurity {
        _descriptor: LocalGuard,
        attributes: SECURITY_ATTRIBUTES,
    }

    impl ProtectedSecurity {
        #[allow(unsafe_code)]
        pub(super) fn from_sddl(sddl: &str) -> io::Result<Self> {
            let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated; `descriptor` is a valid out-pointer and the size is optional.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(last_error(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW",
                ));
            }
            Ok(Self {
                _descriptor: LocalGuard(descriptor),
                attributes: SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: descriptor,
                    bInheritHandle: 0,
                },
            })
        }
    }

    /// One pipe instance restricted to `sddl`, local clients only.
    #[allow(unsafe_code)]
    pub(crate) fn create_pipe_instance(
        name: &str,
        sddl: &str,
        first: bool,
    ) -> io::Result<NamedPipeServer> {
        let mut security = ProtectedSecurity::from_sddl(sddl)?;
        // SAFETY: the attributes and descriptor outlive this call; CreateNamedPipeW copies them.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    name,
                    (&raw mut security.attributes).cast::<c_void>(),
                )
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn create_new_file(
        path: &Path,
        security: &ProtectedSecurity,
    ) -> io::Result<std::fs::File> {
        use std::os::windows::io::FromRawHandle;
        let wide = wide_path(path);
        // SAFETY: `wide` is NUL-terminated and `security` outlives the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &security.attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateFileW"));
        }
        // SAFETY: `handle` is a fresh, owned file handle transferred to `File` exactly once.
        Ok(unsafe { std::fs::File::from_raw_handle(handle) })
    }

    /// Pins the entry without `FILE_SHARE_DELETE`; `FILE_TRAVERSE` is read access to `IoCheckShareAccess`, so traverse-only dirs still block rename/delete.
    #[allow(unsafe_code)]
    pub(super) fn open_dir(path: &Path) -> io::Result<OwnedHandle> {
        let wide = wide_path(path);
        // SAFETY: `wide` is NUL-terminated; no security attributes or template are passed.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        owned(handle, &format!("CreateFileW {}", path.display()))
    }

    /// Opens or creates a lock file without following a reparse point and without truncating it.
    #[allow(unsafe_code)]
    pub(super) fn open_lock_file(
        path: &Path,
        security: &ProtectedSecurity,
    ) -> io::Result<std::fs::File> {
        let wide = wide_path(path);
        // SAFETY: `wide` is NUL-terminated and `security` outlives the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &security.attributes,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        Ok(owned(handle, &format!("CreateFileW {}", path.display()))?.into())
    }

    #[allow(unsafe_code)]
    pub(super) fn attributes(handle: BorrowedHandle<'_>) -> io::Result<u32> {
        // SAFETY: BY_HANDLE_FILE_INFORMATION is plain old data, valid when zeroed.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is a live open handle and `info` is a valid out-pointer.
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
            return Err(last_error("GetFileInformationByHandle"));
        }
        Ok(info.dwFileAttributes)
    }

    /// The `\\?\` DOS path of the handle; `FILE_NAME_OPENED` skips normalization, which needs list access and fails on some UNC shares.
    #[allow(unsafe_code)]
    pub(crate) fn final_path_by_handle(handle: BorrowedHandle<'_>) -> io::Result<PathBuf> {
        let mut buf = vec![0u16; 512];
        loop {
            let capacity = u32::try_from(buf.len()).map_err(io::Error::other)?;
            // SAFETY: `handle` is live and `buf` is writable for `capacity` UTF-16 units.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    handle.as_raw_handle(),
                    buf.as_mut_ptr(),
                    capacity,
                    FILE_NAME_OPENED | VOLUME_NAME_DOS,
                )
            } as usize;
            if len == 0 {
                return Err(last_error("GetFinalPathNameByHandleW"));
            }
            if len < buf.len() {
                buf.truncate(len);
                return Ok(PathBuf::from(OsString::from_wide(&buf)));
            }
            buf.resize(len, 0);
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn create_dir(path: &Path, security: &ProtectedSecurity) -> io::Result<()> {
        let wide = wide_path(path);
        // SAFETY: `wide` is NUL-terminated and `security` outlives the call.
        if unsafe { CreateDirectoryW(wide.as_ptr(), &security.attributes) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
                return Ok(());
            }
            return Err(io::Error::new(
                error.kind(),
                format!("CreateDirectoryW {}: {error}", path.display()),
            ));
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    pub(crate) fn move_replace(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (wide_path(from), wide_path(to));
        // SAFETY: both paths are NUL-terminated.
        if unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(last_error("MoveFileExW"));
        }
        Ok(())
    }

    pub(super) struct DirSecurity {
        pub owner: String,
        pub dacl: Option<Vec<DirAce>>,
    }

    #[allow(unsafe_code)]
    pub(super) fn handle_security(handle: &OwnedHandle) -> io::Result<DirSecurity> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `handle` is open with READ_CONTROL; every out-pointer is valid and unused ones are null.
        let status = unsafe {
            GetSecurityInfo(
                handle.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            let error = io::Error::from_raw_os_error(status as i32);
            return Err(io::Error::new(
                error.kind(),
                format!("GetSecurityInfo: {error}"),
            ));
        }
        let _descriptor = LocalGuard(descriptor);
        // SAFETY: `owner` points into `descriptor`, which lives until the end of this function.
        let owner = unsafe { sid_to_string(owner)? };
        if dacl.is_null() {
            return Ok(DirSecurity { owner, dacl: None });
        }
        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `dacl` points into `descriptor`; `info` is a correctly sized out-buffer.
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(last_error("GetAclInformation"));
        }
        let mut aces = Vec::with_capacity(info.AceCount as usize);
        for index in 0..info.AceCount {
            let mut ace: *mut c_void = std::ptr::null_mut();
            // SAFETY: `index` is below the ACE count and `ace` is a valid out-pointer.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                return Err(last_error("GetAce"));
            }
            // SAFETY: GetAce returned a pointer to an ACE inside `dacl`, which starts with ACE_HEADER.
            let header = unsafe { *ace.cast::<ACE_HEADER>() };
            aces.push(match header.AceType {
                _ if header.AceFlags & INHERIT_ONLY_ACE != 0 => DirAce::InheritOnly,
                ACCESS_ALLOWED_ACE_TYPE => {
                    let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
                    // SAFETY: an ACCESS_ALLOWED ACE carries its mask and SID inline after the header.
                    let (mask, sid) =
                        unsafe { ((*allowed).Mask, (&raw mut (*allowed).SidStart).cast()) };
                    // SAFETY: `sid` points at the ACE's inline SID inside `descriptor`.
                    let sid = unsafe { sid_to_string(sid)? };
                    DirAce::Allow { sid, mask }
                }
                ACCESS_DENIED_ACE_TYPE => DirAce::Deny,
                other => DirAce::Other(other),
            });
        }
        Ok(DirSecurity {
            owner,
            dacl: Some(aces),
        })
    }
}

#[cfg(windows)]
mod named_pipe {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::NamedPipeServer;

    use super::{
        AcceptFuture, AcceptStream, current_user_sid, win, windows_pipe_name_for_sid,
        windows_pipe_sddl_for_sid,
    };
    use crate::error::DaemonError;

    /// Owner pipe `\\.\pipe\akortd-<SID>` with a current-user-only DACL; `first_pipe_instance` refuses squatters.
    pub struct NamedPipeListener {
        name: String,
        sddl: String,
        next: Option<NamedPipeServer>,
    }

    fn terminated() -> io::Error {
        io::Error::other("named pipe listener already terminated")
    }

    impl NamedPipeListener {
        pub fn bind_current_user() -> Result<Self, DaemonError> {
            Self::bind(&current_user_sid()?)
        }

        pub fn bind(sid: &str) -> Result<Self, DaemonError> {
            let name = windows_pipe_name_for_sid(sid)?;
            let sddl = windows_pipe_sddl_for_sid(sid)?;
            let next = win::create_pipe_instance(&name, &sddl, true)?;
            Ok(Self {
                name,
                sddl,
                next: Some(next),
            })
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        /// Waits for a client, then swaps in the next instance so the pipe never disappears.
        /// A failed rollover is fatal: the listener stays terminated and never re-arms.
        pub async fn accept(&mut self) -> io::Result<NamedPipeIo> {
            loop {
                let connected = self.next.as_ref().ok_or_else(terminated)?.connect().await;
                let current = self.next.take();
                self.next = Some(win::create_pipe_instance(&self.name, &self.sddl, false)?);
                let current = current.ok_or_else(terminated)?;
                match connected {
                    Ok(()) => return Ok(NamedPipeIo(current)),
                    Err(error) if is_client_gone(&error) => continue,
                    Err(error) => return Err(error),
                }
            }
        }

        /// `serve_with_incoming_shutdown` source plus the fatal accept error that ended it, if any.
        pub fn into_incoming_with_errors(
            self,
        ) -> (NamedPipeIncoming, tokio::sync::oneshot::Receiver<io::Error>) {
            AcceptStream::new(self, accept_owned)
        }
    }

    fn is_client_gone(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionReset
        )
    }

    fn accept_owned(
        mut listener: NamedPipeListener,
    ) -> AcceptFuture<NamedPipeListener, NamedPipeIo> {
        Box::pin(async move {
            let accepted = listener.accept().await;
            (listener, accepted)
        })
    }

    /// Dropping it closes every unconnected instance.
    pub type NamedPipeIncoming = AcceptStream<NamedPipeListener, NamedPipeIo>;

    pub struct NamedPipeIo(pub NamedPipeServer);

    impl AsyncRead for NamedPipeIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for NamedPipeIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    impl tonic::transport::server::Connected for NamedPipeIo {
        type ConnectInfo = crate::mesh::transport::MeshConnectInfo;

        fn connect_info(&self) -> Self::ConnectInfo {
            crate::mesh::transport::MeshConnectInfo {
                ctx: crate::mesh::ConnCtx::from_peer_transport(
                    crate::daemon::PeerTransport::UnixSocket,
                ),
                remote_addr: None,
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeTokenRecord {
    pub token_id: String,
    pub digest_hex: String,
    pub profile_id: String,
    pub expires_at_ms: i64,
    pub revoked: bool,
}

impl BridgeTokenRecord {
    pub fn is_live(&self, now_ms: i64) -> bool {
        !self.revoked && now_ms < self.expires_at_ms
    }
}

pub fn bridge_token_meta_key(token_id: &str) -> String {
    format!("{BRIDGE_TOKEN_META_PREFIX}{token_id}")
}

pub fn lookup_bridge_token(
    conn: &rusqlite::Connection,
    token_id: &str,
) -> Result<Option<BridgeTokenRecord>, DaemonError> {
    read_meta(conn, &bridge_token_meta_key(token_id))?
        .map(|json| serde_json::from_str(&json).map_err(DaemonError::from))
        .transpose()
}

fn bridge_token_records(
    conn: &rusqlite::Connection,
) -> Result<Vec<BridgeTokenRecord>, DaemonError> {
    let mut stmt = conn.prepare("SELECT value FROM meta WHERE substr(key, 1, ?1) = ?2")?;
    let rows = stmt
        .query_map(
            params![
                BRIDGE_TOKEN_META_PREFIX.len() as i64,
                BRIDGE_TOKEN_META_PREFIX
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    rows.iter()
        .map(|json| serde_json::from_str(json).map_err(DaemonError::from))
        .collect()
}

/// The committed, non-revoked bridge token whose pending file `reconcile_bridge_token_files` may promote.
pub fn current_active_bridge_token_id(
    conn: &rusqlite::Connection,
) -> Result<Option<String>, DaemonError> {
    Ok(bridge_token_records(conn)?
        .into_iter()
        .filter(|record| !record.revoked)
        .map(|record| record.token_id)
        .max())
}

fn write_bridge_token(
    conn: &rusqlite::Connection,
    record: &BridgeTokenRecord,
) -> Result<(), DaemonError> {
    set_meta(
        conn,
        &bridge_token_meta_key(&record.token_id),
        &serde_json::to_string(record)?,
    )
}

/// `commands!` `validate` hook for `MintBridgeTokenRequest`.
pub(crate) fn validate_mint_bridge_token(req: &v1::MintBridgeTokenRequest) -> Result<(), Status> {
    let profile = req.profile_id.as_str();
    if profile.trim().is_empty() || profile.contains([':', '\0']) {
        return Err(Status::invalid_argument(
            "profile_id must be non-empty without ':' or NUL",
        ));
    }
    if req
        .ttl_secs
        .is_some_and(|ttl| ttl == 0 || u64::from(ttl) > MAX_BRIDGE_TTL_SECS)
    {
        return Err(Status::invalid_argument(format!(
            "ttl_secs must be within 1..={MAX_BRIDGE_TTL_SECS}"
        )));
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum AdmittedBridgeMint {
    Staged {
        token_id: String,
        digest_hex: String,
    },
    /// Invalid, unidentified or already-receipted requests: no secret generated, nothing staged.
    Skipped,
}

/// `commands!` admit hook: for a fresh valid request only, mints the secret off the writer into a 0600 pending file.
pub(crate) async fn admit_mint_bridge_token(
    daemon: &AkortDaemon,
    actor: &Actor,
    req: &v1::MintBridgeTokenRequest,
) -> Result<AdmittedBridgeMint, DaemonError> {
    use rand::TryRngCore;
    if validate_mint_bridge_token(req).is_err() {
        return Ok(AdmittedBridgeMint::Skipped);
    }
    let Some(client_request_id) = req
        .meta
        .as_ref()
        .map(|meta| meta.client_request_id.as_str())
        .filter(|id| !id.is_empty())
    else {
        return Ok(AdmittedBridgeMint::Skipped);
    };
    if daemon
        .has_receipt_for_request(actor, client_request_id)
        .await?
    {
        return Ok(AdmittedBridgeMint::Skipped);
    }
    let token_id = uuid::Uuid::now_v7().to_string();
    let mut secret = zeroize::Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng
        .try_fill_bytes(secret.as_mut())
        .map_err(|error| DaemonError::Invalid(format!("os csprng failed: {error}")))?;
    let bearer = zeroize::Zeroizing::new(format!(
        "{}{token_id}:{}",
        crate::authz::BRIDGE_TOKEN_PREFIX,
        hex::encode(*secret)
    ));
    let digest_hex = crate::authz::token_digest_hex(&bearer);
    write_private_file(
        daemon.state_dir(),
        &format!("{BRIDGE_PENDING_PREFIX}{token_id}"),
        bearer.as_bytes(),
    )?;
    Ok(AdmittedBridgeMint::Staged {
        token_id,
        digest_hex,
    })
}

/// `commands!` decide hook: revokes every earlier bridge token and records the admitted one.
pub(crate) fn mint_bridge_token_tx(
    tx: &mut Tx,
    req: &v1::MintBridgeTokenRequest,
    admitted: Result<AdmittedBridgeMint, DaemonError>,
) -> Decision {
    let (token_id, digest_hex) = match admitted {
        Ok(AdmittedBridgeMint::Staged {
            token_id,
            digest_hex,
        }) => (token_id, digest_hex),
        Ok(AdmittedBridgeMint::Skipped) => {
            tracing::warn!("bridge token mint reached decide without a staged secret");
            return Err(unsupported());
        }
        Err(error) => {
            tracing::warn!(%error, "bridge token admission failed");
            return Err(unsupported());
        }
    };
    let db = |error: DaemonError| {
        tracing::warn!(%error, "bridge token ledger write failed");
        unsupported()
    };
    for mut record in bridge_token_records(tx.sql).map_err(db)? {
        if !record.revoked {
            record.revoked = true;
            write_bridge_token(tx.sql, &record).map_err(db)?;
        }
    }
    let ttl = req
        .ttl_secs
        .map_or(DEFAULT_BRIDGE_TTL_SECS, u64::from)
        .min(MAX_BRIDGE_TTL_SECS);
    let record = BridgeTokenRecord {
        token_id,
        digest_hex,
        profile_id: req.profile_id.clone(),
        expires_at_ms: tx.now.timestamp_millis() + ttl as i64 * 1000,
        revoked: false,
    };
    write_bridge_token(tx.sql, &record).map_err(db)?;
    Ok(Accepted::completed(
        1,
        Some(tx.make_ref("bridge_token", &record.token_id, 1)),
    ))
}

/// Promotes the committed active token's pending file to `bridge.token`, then deletes every other pending file.
/// Crash-safe: rerunning it after an interrupted mint recovers the committed credential.
/// Callers must serialize mints so a concurrent mint's pending file is never swept early.
pub(crate) fn reconcile_bridge_token_files(
    state_dir: &Path,
    active_token_id: Option<&str>,
) -> Result<(), DaemonError> {
    let active_pending = active_token_id
        .map(|id| {
            let name = format!("{BRIDGE_PENDING_PREFIX}{id}");
            validate_private_file_name(&name)?;
            Ok::<_, DaemonError>(name)
        })
        .transpose()?;
    #[cfg(unix)]
    {
        use rustix::fs::AtFlags;
        use rustix::io::Errno;
        let dir_fd = open_verified_unix_dir(state_dir)?;
        if let Some(pending) = &active_pending {
            match rustix::fs::renameat(&dir_fd, pending.as_str(), &dir_fd, BRIDGE_TOKEN_FILE) {
                Ok(()) => rustix::fs::fsync(&dir_fd).map_err(std::io::Error::from)?,
                Err(Errno::NOENT) => {}
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
        }
        let mut swept = false;
        for entry in rustix::fs::Dir::read_from(&dir_fd).map_err(std::io::Error::from)? {
            let entry = entry.map_err(std::io::Error::from)?;
            let name = entry.file_name();
            if !name
                .to_bytes()
                .starts_with(BRIDGE_PENDING_PREFIX.as_bytes())
            {
                continue;
            }
            match rustix::fs::unlinkat(&dir_fd, name, AtFlags::empty()) {
                Ok(()) => swept = true,
                Err(Errno::NOENT) => {}
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
        }
        if swept {
            rustix::fs::fsync(&dir_fd).map_err(std::io::Error::from)?;
        }
    }
    #[cfg(not(unix))]
    {
        let pin = open_verified_state_dir(state_dir)?;
        let root = pin.path();
        if let Some(pending) = &active_pending {
            #[cfg(windows)]
            let promoted = win::move_replace(&root.join(pending), &bridge_token_path(root));
            #[cfg(not(windows))]
            let promoted = std::fs::rename(root.join(pending), bridge_token_path(root));
            match promoted {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
        }
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(BRIDGE_PENDING_PREFIX))
            {
                match std::fs::remove_file(entry.path()) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error.into());
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// `commands!` decide hook for `RevokeBridgeTokenRequest`; idempotent on an already revoked token.
pub(crate) fn revoke_bridge_token(tx: &mut Tx, req: &v1::RevokeBridgeTokenRequest) -> Decision {
    let token_id = req.token_id.trim();
    if token_id.is_empty() {
        return Err(invalid());
    }
    let db = |error: DaemonError| {
        tracing::warn!(%error, "bridge token ledger access failed");
        unsupported()
    };
    let mut record = lookup_bridge_token(tx.sql, token_id)
        .map_err(db)?
        .ok_or_else(not_found)?;
    if !record.revoked {
        record.revoked = true;
        write_bridge_token(tx.sql, &record).map_err(db)?;
    }
    Ok(Accepted::completed(
        2,
        Some(tx.make_ref("bridge_token", token_id, 2)),
    ))
}

pub const SESSION_TOKEN_FILE: &str = "session.token";
pub const LOCK_FILE: &str = "akortd.lock";

pub const UNIX_SOCKET_FILE: &str = "akortd.sock";

#[cfg(unix)]
pub async fn bind_uds(
    socket_path: &std::path::Path,
) -> Result<tokio::net::UnixListener, crate::DaemonError> {
    crate::ipc::bind_local_uds(socket_path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            // Socket paths must fit SUN_LEN (~108 bytes), so stay off a possibly deep $TMPDIR.
            let root = if cfg!(unix) {
                PathBuf::from("/tmp")
            } else {
                std::env::temp_dir()
            };
            let unique = uuid::Uuid::now_v7().simple().to_string();
            let path = root.join(format!("akipc-{label}-{}", &unique[20..]));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    fn mint(profile_id: &str, ttl_secs: Option<u32>) -> v1::MintBridgeTokenRequest {
        v1::MintBridgeTokenRequest {
            meta: None,
            profile_id: profile_id.into(),
            ttl_secs,
        }
    }

    fn pending_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|entry| entry.expect("entry").file_name().into_string().ok())
            .filter(|name| name.starts_with(BRIDGE_PENDING_PREFIX))
            .collect();
        names.sort();
        names
    }

    fn meta_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn
    }

    #[test]
    fn no_local_ipc_rpc_is_pending() {
        assert!(PENDING_RPCS.is_empty());
    }

    #[test]
    fn pipe_name_and_sddl_only_accept_canonical_sids() {
        let sid = "S-1-5-21-1004336348-1177238915-682003330-512";
        assert_eq!(
            windows_pipe_name_for_sid(sid).unwrap(),
            format!(r"\\.\pipe\akortd-{sid}")
        );
        assert_eq!(
            windows_pipe_sddl_for_sid(sid).unwrap(),
            format!("D:P(A;;GA;;;{sid})")
        );
        for good in [
            "S-1-5-18",
            "S-1-5-32-544",
            "S-1-5-21-3623811015-3361044348-30300820-1013",
            "S-1-0x000100000000-1",
            "S-1-0xFFFFFFFFFFFF-0",
            "S-1-0xabcdef012345-1",
            "S-1-4294967295-4294967295",
            "S-1-0-0",
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15",
        ] {
            assert_eq!(validate_windows_sid(good).unwrap(), good);
        }
        for bad in [
            "",
            "S-",
            "1-5-21",
            "s-1-5",
            "S-2-5-21",
            "S-1-05-21",
            "S-1-5",
            "S-1-5-4294967296",
            "S-1-4294967296-1",
            "S-1-281474976710655-1",
            "S-1-0x5-21-1",
            "S-1-0x1234-1",
            "S-1-0x0000FFFFFFFF-1",
            "S-1-0x-1",
            "S-1-0x1000000000000-1",
            "S-1-0X000100000000-1",
            "S-1-+5-1",
            "S-1-0X5-1",
            "S-1-5-021",
            "S-1-5-+1",
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16",
            "S-1--5",
            "S-1-5-",
            "S-1-5;GA",
            r"S-1-5\..\x",
            "S-1-5)(A;;GA;;;WD",
            "S-1-5 ",
        ] {
            assert!(validate_windows_sid(bad).is_err(), "{bad:?}");
            assert!(windows_pipe_name_for_sid(bad).is_err(), "{bad:?}");
            assert!(windows_pipe_sddl_for_sid(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn private_dir_acl_rejects_foreign_owners_writers_and_null_dacls() {
        let me = "S-1-5-21-1-2-3-1001";
        let other = "S-1-5-21-1-2-3-1002";
        let leaf =
            |owner: &str, aces: Option<&[DirAce]>| check_dir_acl(owner, aces, me, DirRole::Leaf);
        let allow = |sid: &str, mask: u32| DirAce::Allow {
            sid: sid.into(),
            mask,
        };
        let full = 0x001F_01FF;
        let read_execute = 0x0012_00A9;
        let typical = [
            allow(SYSTEM_SID, full),
            allow(ADMINISTRATORS_SID, full),
            allow(me, full),
            allow("S-1-5-32-545", read_execute),
            allow("S-1-1-0", read_execute),
            DirAce::Deny,
            DirAce::InheritOnly,
        ];
        assert!(leaf(me, Some(&typical)).is_ok());
        assert!(leaf(other, Some(&typical)).is_err());
        assert!(
            leaf(SYSTEM_SID, Some(&typical)).is_err(),
            "leaf must be mine"
        );
        assert!(leaf(me, None).is_err());
        let creator_owner = [allow(me, full), allow(CREATOR_OWNER_SID, full)];
        assert!(leaf(me, Some(&creator_owner)).is_err());
        for (name, mask) in [
            ("FILE_ADD_FILE", 0x2),
            ("FILE_ADD_SUBDIRECTORY", 0x4),
            ("FILE_DELETE_CHILD", 0x40),
            ("FILE_WRITE_ATTRIBUTES", 0x100),
            ("DELETE", 0x1_0000),
            ("WRITE_DAC", 0x4_0000),
            ("WRITE_OWNER", 0x8_0000),
            ("GENERIC_WRITE", 0x4000_0000),
            ("GENERIC_ALL", 0x1000_0000),
        ] {
            let aces = [allow(me, full), allow(other, mask)];
            assert!(leaf(me, Some(&aces)).is_err(), "{name}");
        }
        let exotic = [allow(me, full), DirAce::Other(9)];
        assert!(leaf(me, Some(&exotic)).is_err());
    }

    #[test]
    fn ancestor_acl_allows_stock_volume_roots_but_not_untrusted_replace_rights() {
        let me = "S-1-5-21-1-2-3-1001";
        let authenticated_users = "S-1-5-11";
        let ancestor = |owner: &str, aces: Option<&[DirAce]>| {
            check_dir_acl(owner, aces, me, DirRole::Ancestor)
        };
        let allow = |sid: &str, mask: u32| DirAce::Allow {
            sid: sid.into(),
            mask,
        };
        let full = 0x001F_01FF;
        let stock_c_root = [
            allow(ADMINISTRATORS_SID, full),
            allow(SYSTEM_SID, full),
            allow("S-1-5-32-545", 0x0012_00A9),
            DirAce::InheritOnly,
            allow(authenticated_users, 0x0000_0004),
        ];
        for owner in [TRUSTED_INSTALLER_SID, SYSTEM_SID, ADMINISTRATORS_SID, me] {
            assert!(ancestor(owner, Some(&stock_c_root)).is_ok(), "{owner}");
        }
        assert!(ancestor("S-1-5-21-1-2-3-1002", Some(&stock_c_root)).is_err());
        assert!(ancestor(SYSTEM_SID, None).is_err());
        let with_creator_owner = [allow(CREATOR_OWNER_SID, full), allow(me, full)];
        assert!(ancestor(SYSTEM_SID, Some(&with_creator_owner)).is_ok());
        assert!(
            check_dir_acl(SYSTEM_SID, Some(&stock_c_root), me, DirRole::Leaf).is_err(),
            "the leaf keeps the strict add/replace ban"
        );
        for (name, mask) in [
            ("FILE_ADD_FILE", 0x2),
            ("FILE_DELETE_CHILD", 0x40),
            ("FILE_WRITE_ATTRIBUTES", 0x100),
            ("DELETE", 0x1_0000),
            ("WRITE_DAC", 0x4_0000),
            ("WRITE_OWNER", 0x8_0000),
            ("GENERIC_WRITE", 0x4000_0000),
            ("GENERIC_ALL", 0x1000_0000),
        ] {
            let aces = [allow(SYSTEM_SID, full), allow(authenticated_users, mask)];
            assert!(ancestor(SYSTEM_SID, Some(&aces)).is_err(), "{name}");
        }
        assert!(ancestor(SYSTEM_SID, Some(&[DirAce::Other(9)])).is_err());
        assert!(is_windows_volume_root_canonical(Path::new(r"\\?\C:\")));
        assert!(is_windows_volume_root_canonical(Path::new(
            r"\\?\UNC\fileserver\share"
        )));
        assert!(is_windows_volume_root_canonical(Path::new(
            r"\\?\UNC\fileserver\share\"
        )));
        for redirected in [
            r"\\?\C:\Users\me\subst-target",
            r"\\?\C:",
            r"\\?\UNC\fileserver\share\subdir",
            r"\\?\UNC\fileserver",
            r"\\?\UNC\fileserver\share\\",
            r"\\?\UNC\fileserver\share\\\",
            r"C:\",
        ] {
            assert!(
                !is_windows_volume_root_canonical(Path::new(redirected)),
                "{redirected}"
            );
        }
    }

    #[tokio::test]
    async fn accept_stream_stops_rearming_after_a_fatal_error_and_reports_it() {
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_stream::StreamExt;

        struct Script(VecDeque<std::io::Result<u32>>, Arc<AtomicUsize>);
        fn rearm(mut script: Script) -> AcceptFuture<Script, u32> {
            script.1.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let next = script
                    .0
                    .pop_front()
                    .unwrap_or_else(|| Err(std::io::Error::other("script exhausted")));
                (script, next)
            })
        }
        let arms = Arc::new(AtomicUsize::new(0));
        let script = Script(
            VecDeque::from([
                Ok(1),
                Ok(2),
                Err(std::io::Error::other("rollover failed")),
                Ok(3),
            ]),
            arms.clone(),
        );
        let (mut stream, fatal) = AcceptStream::new(script, rearm);
        assert_eq!(stream.next().await.unwrap().unwrap(), 1);
        assert_eq!(stream.next().await.unwrap().unwrap(), 2);
        assert!(stream.next().await.is_none(), "fatal error ends the stream");
        assert!(stream.next().await.is_none(), "and it stays ended");
        assert_eq!(
            arms.load(Ordering::SeqCst),
            3,
            "never re-armed after the error"
        );
        assert_eq!(
            fatal.await.expect("fatal error delivered").to_string(),
            "rollover failed"
        );
    }

    #[test]
    fn private_file_names_must_be_single_components() {
        for bad in ["", ".", "..", "a/b", r"a\b", "a\0b", "/abs"] {
            assert!(validate_private_file_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_private_file_name(".bridge.token.pending.x").is_ok());
    }

    #[test]
    fn windows_state_dir_components_reject_win32_trimmed_or_ambiguous_names() {
        for bad in [
            "state ", "state.", "state. ", "", ".", "..", "a:b", "a\0b", "a\tb", "a*b", "NUL",
            "con", "Com1", "LPT9.log", "aux .txt",
        ] {
            assert!(
                validate_windows_state_dir_component(bad).is_err(),
                "{bad:?}"
            );
        }
        for good in [
            "akort", ".akort", "v1.0", "AppData", "Local", "console", "com10", "my state",
        ] {
            assert!(
                validate_windows_state_dir_component(good).is_ok(),
                "{good:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_private_file_is_0600_in_0700_dir_and_replaces_atomically() {
        let root = TempDir::new("private-file");
        let dir = root.0.join("state");
        let path = write_private_file(&dir, "secret", b"one").expect("first write");
        assert_eq!(path, dir.join("secret"));
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        write_private_file(&dir, "secret", b"two").expect("replace");
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(mode(&path), 0o600);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, [std::ffi::OsString::from("secret")]);
        assert!(write_private_file(&dir, "../escape", b"x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_refuses_symlinks_and_lax_ancestors() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new("verify");
        let real = root.0.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err(), "symlinked leaf refused");
        assert!(write_private_file(&link, "secret", b"x").is_err());
        assert!(!real.join("secret").exists());

        let via_link = link.join("nested");
        ensure_private_dir(&via_link).expect("an own symlinked ancestor is trusted");
        assert_eq!(mode(&real.join("nested")), 0o700);

        let lax = root.0.join("lax");
        std::fs::create_dir(&lax).unwrap();
        std::fs::set_permissions(&lax, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            ensure_private_dir(&lax.join("state")).is_err(),
            "world-writable ancestor"
        );
        assert!(!lax.join("state").exists());
        std::fs::set_permissions(&lax, std::fs::Permissions::from_mode(0o1777)).unwrap();
        ensure_private_dir(&lax.join("state")).expect("sticky ancestor like /tmp");
        assert!(ensure_private_dir(&root.0.join("a/../b")).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn group_or_world_writable_leaf_dirs_are_refused_not_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new("lax-leaf");
        for lax in [0o770, 0o777, 0o720, 0o702, 0o775] {
            let dir = root.0.join(format!("state-{lax:o}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(lax)).unwrap();
            assert!(ensure_private_dir(&dir).is_err(), "{lax:o}");
            assert!(open_verified_state_dir(&dir).is_err(), "{lax:o}");
            assert!(write_private_file(&dir, "secret", b"x").is_err(), "{lax:o}");
            assert!(
                open_private_lock_file(&dir, "akortd.lock").is_err(),
                "{lax:o}"
            );
            assert!(
                bind_local_uds(&dir.join("akortd.sock")).await.is_err(),
                "{lax:o}"
            );
            assert_eq!(mode(&dir), lax, "{lax:o} is left untouched, not chmod'd");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "{lax:o}");
        }
        let readable = root.0.join("state-755");
        std::fs::create_dir(&readable).unwrap();
        std::fs::set_permissions(&readable, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&readable).expect("0755 tightens");
        assert_eq!(mode(&readable), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn private_lock_file_never_follows_links_or_truncates() {
        use std::io::{Read, Write};
        let root = TempDir::new("lock");
        let dir = root.0.join("state");
        let mut lock = open_private_lock_file(&dir, "akortd.lock").expect("create");
        assert_eq!(mode(&dir.join("akortd.lock")), 0o600);
        lock.write_all(b"pid 1\n").unwrap();
        drop(lock);
        let mut again = open_private_lock_file(&dir, "akortd.lock").expect("reopen");
        let mut kept = String::new();
        again.read_to_string(&mut kept).unwrap();
        assert_eq!(kept, "pid 1\n", "reopening never truncates");

        let canary = root.0.join("canary");
        std::fs::write(&canary, b"precious").unwrap();
        std::os::unix::fs::symlink(&canary, dir.join("link.lock")).unwrap();
        assert!(open_private_lock_file(&dir, "link.lock").is_err());
        assert_eq!(std::fs::read(&canary).unwrap(), b"precious");
        std::fs::create_dir(dir.join("dir.lock")).unwrap();
        assert!(open_private_lock_file(&dir, "dir.lock").is_err());
        for bad in ["", ".", "..", "../x", "a/b", "a\0b"] {
            assert!(open_private_lock_file(&dir, bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_local_uds_secures_replaces_stale_and_refuses_live_or_foreign() {
        use std::os::unix::fs::FileTypeExt;
        let root = TempDir::new("uds");
        let dir = root.0.join("state");
        let sock = dir.join("akortd.sock");

        let live = bind_local_uds(&sock).await.expect("fresh bind");
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&sock), 0o600);
        assert!(
            bind_local_uds(&sock).await.is_err(),
            "an active socket is never replaced"
        );
        drop(live);

        assert!(
            std::fs::symlink_metadata(&sock)
                .unwrap()
                .file_type()
                .is_socket()
        );
        let rebound = bind_local_uds(&sock).await.expect("stale socket replaced");
        assert_eq!(mode(&sock), 0o600);
        drop(rebound);

        std::fs::remove_file(&sock).unwrap();
        std::fs::write(&sock, b"not a socket").unwrap();
        assert!(bind_local_uds(&sock).await.is_err(), "non-socket refused");
        assert_eq!(std::fs::read(&sock).unwrap(), b"not a socket");

        std::fs::remove_file(&sock).unwrap();
        std::os::unix::fs::symlink(root.0.join("elsewhere"), &sock).unwrap();
        assert!(bind_local_uds(&sock).await.is_err(), "symlink refused");
        assert!(!root.0.join("elsewhere").exists());
    }

    #[test]
    fn mint_validation_rejects_bad_profiles_and_ttls() {
        assert!(validate_mint_bridge_token(&mint("default", None)).is_ok());
        assert!(validate_mint_bridge_token(&mint("default", Some(1))).is_ok());
        let max = u32::try_from(MAX_BRIDGE_TTL_SECS).unwrap();
        assert!(validate_mint_bridge_token(&mint("default", Some(max))).is_ok());
        for (profile, ttl) in [
            ("", None),
            ("   ", None),
            ("a:b", None),
            ("a\0b", None),
            ("default", Some(0)),
            ("default", Some(max + 1)),
        ] {
            let err = validate_mint_bridge_token(&mint(profile, ttl)).expect_err(profile);
            assert_eq!(
                err.code(),
                tonic::Code::InvalidArgument,
                "{profile:?} {ttl:?}"
            );
        }
    }

    #[test]
    fn bridge_token_record_round_trips_through_meta() {
        let conn = meta_conn();
        let record = BridgeTokenRecord {
            token_id: "tok-1".into(),
            digest_hex: "ab".repeat(32),
            profile_id: "default".into(),
            expires_at_ms: 1_000,
            revoked: false,
        };
        assert_eq!(lookup_bridge_token(&conn, "tok-1").unwrap(), None);
        write_bridge_token(&conn, &record).unwrap();
        assert_eq!(bridge_token_meta_key("tok-1"), "bridge.token.tok-1");
        assert_eq!(
            lookup_bridge_token(&conn, "tok-1").unwrap(),
            Some(record.clone())
        );
        assert!(crate::authz::check_bridge_token_live(&record, 999).is_ok());
        assert_eq!(
            crate::authz::check_bridge_token_live(&record, 1_000)
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        assert!(record.is_live(999));
        assert!(!record.is_live(1_000));
        let revoked = BridgeTokenRecord {
            revoked: true,
            ..record.clone()
        };
        assert_eq!(
            crate::authz::check_bridge_token_live(&revoked, 999)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        write_bridge_token(&conn, &revoked).unwrap();
        let bridge = |token_id: &str| Actor {
            principal: "owner".into(),
            device: crate::authz::bridge_device_id(token_id),
            kind: crate::authz::ActorKind::Bridge {
                token_id: token_id.into(),
                profile_id: "default".into(),
            },
        };
        let state = crate::state::DaemonState::default();
        write_bridge_token(
            &conn,
            &BridgeTokenRecord {
                token_id: "tok-2".into(),
                ..record
            },
        )
        .unwrap();
        let verify = |token_id: &str, now_ms: i64| {
            crate::authz::verify_actor_active_in_tx_at(&conn, &state, &bridge(token_id), now_ms)
        };
        assert!(verify("tok-2", 999).is_ok());
        assert_eq!(
            verify("tok-2", 1_000).unwrap_err().code(),
            tonic::Code::Unauthenticated,
            "expired bridge token"
        );
        for gone in ["tok-1", "missing"] {
            assert_eq!(
                verify(gone, 999).expect_err(gone).code(),
                tonic::Code::PermissionDenied
            );
        }
    }

    #[test]
    fn current_active_bridge_token_is_the_newest_unrevoked_record() {
        let conn = meta_conn();
        assert_eq!(current_active_bridge_token_id(&conn).unwrap(), None);
        let record = |token_id: &str, revoked: bool| BridgeTokenRecord {
            token_id: token_id.into(),
            digest_hex: "ab".repeat(32),
            profile_id: "default".into(),
            expires_at_ms: 1_000,
            revoked,
        };
        write_bridge_token(&conn, &record("0001", true)).unwrap();
        assert_eq!(current_active_bridge_token_id(&conn).unwrap(), None);
        write_bridge_token(&conn, &record("0002", false)).unwrap();
        write_bridge_token(&conn, &record("0003", true)).unwrap();
        assert_eq!(
            current_active_bridge_token_id(&conn).unwrap().as_deref(),
            Some("0002")
        );
        write_bridge_token(&conn, &record("0004", false)).unwrap();
        assert_eq!(
            current_active_bridge_token_id(&conn).unwrap().as_deref(),
            Some("0004")
        );
    }

    #[test]
    fn reconcile_promotes_only_the_active_pending_file_then_sweeps() {
        let root = TempDir::new("reconcile");
        let dir = &root.0;
        let stage = |id: &str, body: &[u8]| {
            write_private_file(dir, &format!("{BRIDGE_PENDING_PREFIX}{id}"), body).unwrap()
        };
        stage("a", b"akort-bridge:a:1");
        stage("b", b"akort-bridge:b:2");
        reconcile_bridge_token_files(dir, Some("a")).unwrap();
        assert_eq!(
            std::fs::read(bridge_token_path(dir)).unwrap(),
            b"akort-bridge:a:1"
        );
        #[cfg(unix)]
        assert_eq!(mode(&bridge_token_path(dir)), 0o600);
        assert!(pending_files(dir).is_empty());

        stage("c", b"akort-bridge:c:3");
        reconcile_bridge_token_files(dir, Some("a")).unwrap();
        assert!(
            pending_files(dir).is_empty(),
            "a stray pending secret is swept"
        );
        assert_eq!(
            std::fs::read(bridge_token_path(dir)).unwrap(),
            b"akort-bridge:a:1",
            "an already promoted credential is kept"
        );

        stage("d", b"akort-bridge:d:4");
        reconcile_bridge_token_files(dir, None).unwrap();
        assert!(pending_files(dir).is_empty());
        assert_eq!(
            std::fs::read(bridge_token_path(dir)).unwrap(),
            b"akort-bridge:a:1"
        );
        assert!(reconcile_bridge_token_files(dir, Some("../x")).is_err());
    }

    #[tokio::test]
    async fn admission_stages_secrets_only_for_fresh_valid_mints() {
        let root = TempDir::new("admit");
        let daemon = AkortDaemon::open(crate::daemon::DaemonConfig::new(&root.0).with_atlas_seed())
            .expect("open");
        let owner = Actor::owner();
        let request = |profile_id: &str| v1::MintBridgeTokenRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                target: Some(v1::Target {
                    environment_id: crate::fixture::ids::ENV_LOCAL.into(),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: owner.device.clone(),
            }),
            profile_id: profile_id.into(),
            ttl_secs: Some(60),
        };
        let skipped = |admitted| matches!(admitted, Ok(AdmittedBridgeMint::Skipped));

        assert!(skipped(
            admit_mint_bridge_token(&daemon, &owner, &request("bad:profile")).await
        ));
        let unidentified = v1::MintBridgeTokenRequest {
            meta: None,
            ..request("default")
        };
        assert!(skipped(
            admit_mint_bridge_token(&daemon, &owner, &unidentified).await
        ));
        assert!(
            pending_files(&root.0).is_empty(),
            "nothing staged for rejected requests"
        );

        let minted = request("default");
        daemon
            .mint_bridge_token(&owner, minted.clone())
            .await
            .expect("mint");
        assert!(skipped(
            admit_mint_bridge_token(&daemon, &owner, &minted).await
        ));
        let conflicting = v1::MintBridgeTokenRequest {
            profile_id: "other".into(),
            ..minted
        };
        assert!(skipped(
            admit_mint_bridge_token(&daemon, &owner, &conflicting).await
        ));
        assert!(pending_files(&root.0).is_empty(), "replays stage no secret");

        let fresh = admit_mint_bridge_token(&daemon, &owner, &request("default")).await;
        let Ok(AdmittedBridgeMint::Staged { token_id, .. }) = fresh else {
            panic!("fresh mint must stage: {fresh:?}");
        };
        assert_eq!(
            pending_files(&root.0),
            [format!("{BRIDGE_PENDING_PREFIX}{token_id}")]
        );
        daemon.shutdown();
    }

    #[cfg(windows)]
    struct ResetAcl(PathBuf);

    #[cfg(windows)]
    impl Drop for ResetAcl {
        fn drop(&mut self) {
            let _ = std::process::Command::new("icacls")
                .arg(&self.0)
                .arg("/reset")
                .output();
        }
    }

    #[cfg(windows)]
    #[test]
    fn traverse_only_ancestor_is_walked_and_pins_the_leaf() {
        let root = TempDir::new("trav");
        let anc = root.0.join("anc");
        let leaf = anc.join("leaf");
        drop(open_verified_state_dir(&leaf).expect("create protected leaf"));
        let sid = current_user_sid().expect("sid");
        let _reset = ResetAcl(anc.clone());
        let status = std::process::Command::new("icacls")
            .arg(&anc)
            .args(["/inheritance:r", "/grant:r", &format!("*{sid}:(X,RA,RC,S)")])
            .output()
            .expect("run icacls");
        assert!(status.status.success(), "icacls: {status:?}");
        assert!(
            std::fs::read_dir(&anc).is_err(),
            "negative control: the ancestor must not be listable"
        );
        let pinned = open_verified_state_dir(&leaf).expect("walk a traverse-only ancestor");
        let moved = root.0.join("moved");
        let error = std::fs::rename(&leaf, &moved).expect_err("pinned leaf moved");
        assert_eq!(error.raw_os_error(), Some(32), "{error}");
        drop(pinned);
        std::fs::rename(&leaf, &moved).expect("leaf renames after pin drops");
    }
}
