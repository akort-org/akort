//! Per-agent isolated XDG runtime homes, credential seeding, and environment sanitization for OpenCode.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
};

#[cfg(unix)]
use akort_daemon_containment::containment::{
    DirChainMode, agent_home_dir, ensure_agent_home_dir, open_private_dir_chain,
};
use akort_daemon_routing::routing::accounts::{
    resolve_and_verify_launch_home, verify_isolated_cli_home,
};
use akort_providers::pool::PoolError;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use crate::auth::{LOGIN_FILE, is_valid_provider_id};
use crate::{create_private_dir, launch_error};

pub(crate) const XDG_HOME_DIRS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", ".xdg/config"),
    ("XDG_DATA_HOME", ".xdg/data"),
    ("XDG_STATE_HOME", ".xdg/state"),
    ("XDG_CACHE_HOME", ".xdg/cache"),
];
pub(crate) const AGENT_RUNTIME_SUBDIR: &str = "opencode-xdg";
pub(crate) const OPENCODE_DATA_COMPONENTS: [&str; 3] = [".xdg", "data", "opencode"];
pub(crate) const OPENCODE_DB_FILE: &str = "opencode.db";
pub(crate) const MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;
const MAX_OPENCODE_DB_BYTES: u64 = 64 * 1024 * 1024;
const STRIPPED_CONFIG_ENV_VARS: [&str; 2] = ["OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"];
const ISOLATED_HOME_ENV_VARS: [&str; 6] = [
    "HOME",
    "USERPROFILE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];

fn refuse(msg: impl std::fmt::Display) -> PoolError {
    PoolError::LaunchRefused(format!("opencode: {msg}"))
}

fn launch_err(msg: impl std::fmt::Display) -> PoolError {
    PoolError::Launch(format!("opencode: {msg}"))
}

#[cfg(not(unix))]
fn unix_required() -> PoolError {
    refuse("isolated runtime homes require Unix private directory enforcement")
}

pub(crate) fn account_dir_hash(account_key: &str) -> String {
    crate::digest_hex(&[account_key])[..16].to_owned()
}

fn create_strict_private_subpath(base: &Path, parts: &[&str]) -> Result<PathBuf, PoolError> {
    #[cfg(unix)]
    {
        let os_parts: Vec<&std::ffi::OsStr> = parts.iter().map(std::ffi::OsStr::new).collect();
        open_private_dir_chain(base, &os_parts, DirChainMode::CreateStrictPrivate)
            .map_err(launch_error)?;
    }
    let path = parts.iter().fold(base.to_path_buf(), |acc, p| acc.join(p));
    #[cfg(not(unix))]
    create_private_dir(&path)?;
    Ok(path)
}

#[cfg(unix)]
fn validate_single_name(name: &str) -> Result<(), PoolError> {
    let valid = !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0']);
    valid
        .then_some(())
        .ok_or_else(|| refuse(format!("invalid path component {name:?}")))
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum LeafPerm {
    StrictPrivate,
    ClosedToOthers,
}

#[cfg(unix)]
fn check_dir_fd(
    fd: BorrowedFd<'_>,
    label: &str,
    uid: u32,
    perm: LeafPerm,
) -> Result<(), PoolError> {
    let st = rustix::fs::fstat(fd).map_err(|e| refuse(format!("fstat {label}: {e}")))?;
    if rustix::fs::FileType::from_raw_mode(st.st_mode) != rustix::fs::FileType::Directory {
        return Err(refuse(format!("{label} must be a directory")));
    } else if st.st_uid != uid {
        return Err(refuse(format!("{label} belongs to another user")));
    }
    match perm {
        LeafPerm::StrictPrivate if st.st_mode & 0o077 != 0 => {
            Err(refuse(format!("{label} must be private (0700)")))
        }
        LeafPerm::ClosedToOthers if st.st_mode & 0o022 != 0 => {
            Err(refuse(format!("{label} is writable by group or others")))
        }
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn open_pinned_dir_with_leaf(
    base: &Path,
    components: &[&str],
    create: bool,
    leaf_perm: LeafPerm,
) -> Result<Option<OwnedFd>, PoolError> {
    use rustix::fs::{Mode, OFlags, fchmod, mkdirat, open, openat};
    use rustix::io::Errno;
    use std::path::Component;
    if !base.is_absolute()
        || base
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(refuse(format!("invalid base directory {}", base.display())));
    }
    let uid = rustix::process::geteuid().as_raw();
    let flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let map_err = |label: &str, err: Errno| match err {
        Errno::LOOP | Errno::NOTDIR | Errno::MLINK => refuse(format!(
            "{label} must be a private directory, not a symlink"
        )),
        other => refuse(format!("opening {label}: {other}")),
    };
    let mut cur = match open(base, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if !create => return Ok(None),
        Err(err) => return Err(map_err(&base.display().to_string(), err)),
    };
    check_dir_fd(
        cur.as_fd(),
        &base.display().to_string(),
        uid,
        LeafPerm::StrictPrivate,
    )?;
    for (idx, &comp) in components.iter().enumerate() {
        validate_single_name(comp)?;
        let mut created_now = false;
        if create {
            match mkdirat(&cur, comp, Mode::RWXU) {
                Ok(()) => created_now = true,
                Err(Errno::EXIST) => {}
                Err(Errno::LOOP | Errno::NOTDIR | Errno::ACCESS) => {
                    return Err(refuse(format!("cannot create private dir {comp}")));
                }
                Err(err) => return Err(launch_err(format!("creating private dir {comp}: {err}"))),
            }
        }
        let next = match openat(&cur, comp, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(err) => return Err(map_err(comp, err)),
        };
        if created_now {
            fchmod(&next, Mode::RWXU).map_err(|e| refuse(format!("chmod {comp} 0700: {e}")))?;
        }
        let perm = if idx + 1 == components.len() {
            leaf_perm
        } else {
            LeafPerm::StrictPrivate
        };
        check_dir_fd(next.as_fd(), comp, uid, perm)?;
        cur = next;
    }
    Ok(Some(cur))
}

#[cfg(unix)]
pub(crate) fn open_pinned_private_dir(
    base: &Path,
    components: &[&str],
    create: bool,
) -> Result<Option<OwnedFd>, PoolError> {
    open_pinned_dir_with_leaf(base, components, create, LeafPerm::StrictPrivate)
}

#[cfg(unix)]
pub(crate) fn open_account_opencode_dir(account_home: &Path) -> Result<Option<OwnedFd>, PoolError> {
    open_pinned_dir_with_leaf(
        account_home,
        &OPENCODE_DATA_COMPONENTS,
        false,
        LeafPerm::ClosedToOthers,
    )
}

#[cfg(unix)]
pub(crate) fn stage_private_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    bytes: &[u8],
) -> Result<String, PoolError> {
    use rustix::fs::{AtFlags, Mode, OFlags, fchmod, openat, unlinkat};
    validate_single_name(name)?;
    let temp = format!(".{name}.tmp.{}", uuid::Uuid::now_v7());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR;
    let mut file = File::from(
        openat(dir_fd, &temp, flags, mode)
            .map_err(|e| launch_err(format!("staging {name}: {e}")))?,
    );
    let res = fchmod(&file, mode)
        .map_err(|e| launch_err(format!("chmod {name}: {e}")))
        .and_then(|()| {
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|e| launch_err(format!("writing {name}: {e}")))
        });
    drop(file);
    if let Err(err) = res {
        let _ = unlinkat(dir_fd, &temp, AtFlags::empty());
        return Err(err);
    }
    Ok(temp)
}

#[cfg(unix)]
pub(crate) fn publish_staged_file_at(
    dir_fd: BorrowedFd<'_>,
    temp: &str,
    name: &str,
) -> Result<(), PoolError> {
    use rustix::fs::{fsync, renameat};
    validate_single_name(name)?;
    renameat(dir_fd, temp, dir_fd, name)
        .map_err(|e| launch_err(format!("publishing {name}: {e}")))?;
    fsync(dir_fd).map_err(|e| launch_err(format!("syncing dir for {name}: {e}")))
}

#[cfg(unix)]
pub(crate) fn write_private_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    bytes: &[u8],
) -> Result<(), PoolError> {
    use rustix::fs::{AtFlags, unlinkat};
    let temp = stage_private_file_at(dir_fd, name, bytes)?;
    if let Err(err) = publish_staged_file_at(dir_fd, &temp, name) {
        let _ = unlinkat(dir_fd, &temp, AtFlags::empty());
        return Err(err);
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn remove_file_at(dir_fd: BorrowedFd<'_>, name: &str) -> Result<(), PoolError> {
    use rustix::fs::{AtFlags, FileType, fsync, statat, unlinkat};
    use rustix::io::Errno;
    validate_single_name(name)?;
    match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(launch_err(format!("stat {name}: {e}"))),
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => {
            return Err(refuse(format!("{name} is a directory, not a file")));
        }
        Ok(_) => {}
    }
    match unlinkat(dir_fd, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(launch_err(format!("removing {name}: {e}"))),
    }
    fsync(dir_fd).map_err(|e| launch_err(format!("syncing dir for {name}: {e}")))
}

#[cfg(unix)]
fn open_regular_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    max_bytes: u64,
) -> Result<Option<File>, PoolError> {
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;
    validate_single_name(name)?;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = match openat(dir_fd, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP | Errno::MLINK) => {
            return Err(refuse(format!("{name} must not be a symlink")));
        }
        Err(e) => return Err(refuse(format!("opening {name}: {e}"))),
    };
    let meta = file
        .metadata()
        .map_err(|e| refuse(format!("stat {name}: {e}")))?;
    let (uid, primary_gid) = (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    );
    let private_group = meta.gid() == primary_gid && meta.gid() == uid;
    if !meta.is_file() {
        return Err(refuse(format!("{name} must be a regular file")));
    } else if meta.uid() != uid {
        return Err(refuse(format!("{name} belongs to another user")));
    } else if meta.mode() & 0o002 != 0 || (meta.mode() & 0o020 != 0 && !private_group) {
        return Err(refuse(format!("{name} is writable by other users")));
    } else if meta.len() > max_bytes {
        return Err(refuse(format!("{name} exceeds {max_bytes} bytes")));
    }
    Ok(Some(file))
}

#[cfg(unix)]
pub(crate) fn read_private_file_at(
    dir_fd: BorrowedFd<'_>,
    name: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, PoolError> {
    let Some(file) = open_regular_file_at(dir_fd, name, max_bytes)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| launch_err(format!("reading {name}: {e}")))?;
    (bytes.len() as u64 <= max_bytes)
        .then_some(Some(bytes))
        .ok_or_else(|| refuse(format!("{name} exceeds {max_bytes} bytes")))
}

#[cfg(unix)]
struct TempDirGuard(PathBuf);
#[cfg(unix)]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copies a pinned `opencode.db` (and optional `-wal`) into a private temp dir so SQLite never traverses untrusted paths.
#[cfg(unix)]
pub(crate) fn read_db_credentials_at(
    dir_fd: BorrowedFd<'_>,
) -> Result<Option<Map<String, Value>>, PoolError> {
    let Some(db_file) = open_regular_file_at(dir_fd, OPENCODE_DB_FILE, MAX_OPENCODE_DB_BYTES)?
    else {
        return Ok(None);
    };
    let wal_file = open_regular_file_at(dir_fd, "opencode.db-wal", MAX_OPENCODE_DB_BYTES)?;
    let scratch =
        TempDirGuard(std::env::temp_dir().join(format!("akort-oc-db-{}", uuid::Uuid::now_v7())));
    create_private_dir(&scratch.0)?;
    let copy_bounded = |src: File, dst: &Path| -> Result<(), PoolError> {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dst)
            .map_err(|e| launch_err(format!("staging db snapshot: {e}")))?;
        let n = std::io::copy(&mut src.take(MAX_OPENCODE_DB_BYTES + 1), &mut out)
            .map_err(|e| launch_err(format!("copying db snapshot: {e}")))?;
        (n <= MAX_OPENCODE_DB_BYTES)
            .then_some(())
            .ok_or_else(|| refuse("opencode.db exceeds size limit"))
    };
    let temp_db = scratch.0.join(OPENCODE_DB_FILE);
    copy_bounded(db_file, &temp_db)?;
    if let Some(wal) = wal_file {
        copy_bounded(wal, &scratch.0.join("opencode.db-wal"))?;
    }
    Ok(read_credentials_from_opencode_db(&temp_db))
}

pub(crate) fn ensure_xdg_home_dirs(home: &Path) -> std::io::Result<()> {
    let chains: [&[&str]; 4] = [
        &[".xdg", "config"],
        &OPENCODE_DATA_COMPONENTS,
        &[".xdg", "state"],
        &[".xdg", "cache"],
    ];
    #[cfg(unix)]
    for parts in chains {
        let os_parts: Vec<&std::ffi::OsStr> = parts.iter().map(std::ffi::OsStr::new).collect();
        open_private_dir_chain(home, &os_parts, DirChainMode::CreateStrictPrivate)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
    }
    #[cfg(not(unix))]
    for parts in chains {
        std::fs::create_dir_all(parts.iter().fold(home.to_path_buf(), |acc, p| acc.join(p)))?;
    }
    Ok(())
}

pub(crate) fn apply_isolated_env(env: &mut BTreeMap<String, String>, runtime_home: &Path) {
    let strip = |env: &mut BTreeMap<String, String>, names: &[&str]| -> Vec<String> {
        let matched: Vec<String> = env
            .keys()
            .filter(|k| names.iter().any(|n| k.eq_ignore_ascii_case(n)))
            .cloned()
            .collect();
        matched.iter().for_each(|k| {
            env.remove(k);
        });
        matched
    };
    for key in strip(env, &STRIPPED_CONFIG_ENV_VARS) {
        tracing::warn!(code = "opencode_config_env_stripped", env_var = %key, "stripped config override from opencode launch environment");
    }
    strip(env, &ISOLATED_HOME_ENV_VARS);
    let home = runtime_home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home.clone());
    env.insert("USERPROFILE".into(), home);
    for (var, subdir) in XDG_HOME_DIRS {
        env.insert(
            var.into(),
            runtime_home.join(subdir).to_string_lossy().into_owned(),
        );
    }
}

pub(crate) fn resolve_account_home(
    daemon_state_dir: &Path,
    account_key: &str,
    extra_user_homes: &[&Path],
) -> Result<Option<PathBuf>, PoolError> {
    if std::fs::symlink_metadata(daemon_state_dir).is_err() {
        create_private_dir(daemon_state_dir)?;
    }
    resolve_and_verify_launch_home(
        daemon_state_dir,
        "opencode",
        account_key,
        None,
        extra_user_homes,
    )
    .map_err(refuse)
}

pub(crate) fn expected_agent_runtime_home(
    daemon_state_dir: &Path,
    agent_id: &str,
    account_key: &str,
) -> Result<PathBuf, PoolError> {
    #[cfg(not(unix))]
    {
        let _ = (daemon_state_dir, agent_id, account_key);
        Err(unix_required())
    }
    #[cfg(unix)]
    {
        let state = std::fs::canonicalize(daemon_state_dir).map_err(|e| {
            refuse(format!(
                "daemon state dir {}: {e}",
                daemon_state_dir.display()
            ))
        })?;
        Ok(agent_home_dir(&state, agent_id)
            .map_err(launch_error)?
            .join(AGENT_RUNTIME_SUBDIR)
            .join(account_dir_hash(account_key)))
    }
}

fn verify_runtime_home_bounds(
    runtime_home: &Path,
    allowed_root: &Path,
    extra_user_homes: &[&Path],
) -> Result<(), PoolError> {
    verify_isolated_cli_home(runtime_home, extra_user_homes).map_err(refuse)?;
    let canon_root = std::fs::canonicalize(allowed_root)
        .map_err(|e| refuse(format!("runtime root {}: {e}", allowed_root.display())))?;
    let canon_home = std::fs::canonicalize(runtime_home)
        .map_err(|e| refuse(format!("runtime home {}: {e}", runtime_home.display())))?;
    if !canon_home.starts_with(&canon_root) || canon_home == canon_root {
        return Err(refuse(format!(
            "runtime home {} escapes {}",
            canon_home.display(),
            canon_root.display()
        )));
    }
    Ok(())
}

fn ensure_runtime_xdg(runtime_home: &Path) -> Result<(), PoolError> {
    #[cfg(not(unix))]
    {
        let _ = runtime_home;
        Err(unix_required())
    }
    #[cfg(unix)]
    {
        for parts in [
            &[".xdg", "config"][..],
            &OPENCODE_DATA_COMPONENTS[..],
            &[".xdg", "state"][..],
            &[".xdg", "cache"][..],
        ] {
            open_pinned_private_dir(runtime_home, parts, true)?;
        }
        Ok(())
    }
}

pub(crate) fn prepare_agent_runtime_home(
    daemon_state_dir: &Path,
    agent_id: &str,
    account_key: &str,
    extra_user_homes: &[&Path],
) -> Result<PathBuf, PoolError> {
    #[cfg(not(unix))]
    {
        let _ = (daemon_state_dir, agent_id, account_key, extra_user_homes);
        Err(unix_required())
    }
    #[cfg(unix)]
    {
        if std::fs::symlink_metadata(daemon_state_dir).is_err() {
            create_private_dir(daemon_state_dir)?;
        }
        let agent_home = ensure_agent_home_dir(daemon_state_dir, agent_id).map_err(launch_error)?;
        let acct_hash = account_dir_hash(account_key);
        let runtime_home =
            create_strict_private_subpath(&agent_home, &[AGENT_RUNTIME_SUBDIR, &acct_hash])?;
        verify_runtime_home_bounds(
            &runtime_home,
            agent_home.parent().unwrap_or(daemon_state_dir),
            extra_user_homes,
        )?;
        ensure_runtime_xdg(&runtime_home)?;
        Ok(runtime_home)
    }
}

pub(crate) fn prepare_shared_runtime_home(
    daemon_state_dir: Option<&Path>,
    instance_dir: &Path,
    instance_id: &str,
) -> Result<(PathBuf, Option<PathBuf>), PoolError> {
    let (runtime_home, allowed_root, external_cleanup) = match daemon_state_dir {
        Some(dsd) => {
            if std::fs::symlink_metadata(dsd).is_err() {
                create_private_dir(dsd)?;
            }
            let base = std::fs::canonicalize(dsd)
                .map_err(|e| launch_err(format!("daemon state dir {}: {e}", dsd.display())))?;
            let home = create_strict_private_subpath(&base, &["opencode-shared", instance_id])?;
            (home.clone(), base.join("opencode-shared"), Some(home))
        }
        None => (
            create_strict_private_subpath(instance_dir, &["runtime-home"])?,
            instance_dir.to_path_buf(),
            None,
        ),
    };
    verify_runtime_home_bounds(&runtime_home, &allowed_root, &[])?;
    ensure_runtime_xdg(&runtime_home)?;
    Ok((runtime_home, external_cleanup))
}

pub(crate) fn seed_runtime_credentials(
    account_home: Option<&Path>,
    runtime_home: &Path,
) -> Result<(), PoolError> {
    ensure_runtime_xdg(runtime_home)?;
    #[cfg(not(unix))]
    {
        let _ = account_home;
        Err(unix_required())
    }
    #[cfg(unix)]
    {
        let target_fd = open_pinned_private_dir(runtime_home, &OPENCODE_DATA_COMPONENTS, true)?
            .ok_or_else(|| refuse("runtime data directory missing"))?;
        match account_home
            .map(read_account_auth_bytes)
            .transpose()?
            .flatten()
        {
            Some(bytes) => write_private_file_at(target_fd.as_fd(), LOGIN_FILE, &bytes),
            None => remove_file_at(target_fd.as_fd(), LOGIN_FILE),
        }
    }
}

#[cfg(unix)]
pub(crate) fn read_account_auth_at(dir_fd: BorrowedFd<'_>) -> Result<Option<Vec<u8>>, PoolError> {
    if let Some(bytes) = read_private_file_at(dir_fd, LOGIN_FILE, MAX_AUTH_FILE_BYTES)? {
        return Ok(Some(bytes));
    }
    Ok(read_db_credentials_at(dir_fd)?.and_then(|m| serde_json::to_vec(&Value::Object(m)).ok()))
}

pub(crate) fn read_account_auth_bytes(account_home: &Path) -> Result<Option<Vec<u8>>, PoolError> {
    #[cfg(not(unix))]
    {
        let _ = account_home;
        Err(unix_required())
    }
    #[cfg(unix)]
    {
        let Some(dir_fd) = open_account_opencode_dir(account_home)? else {
            return Ok(None);
        };
        read_account_auth_at(dir_fd.as_fd())
    }
}

fn read_credentials_from_opencode_db(db_path: &Path) -> Option<Map<String, Value>> {
    let warn = |msg: &str| tracing::warn!(code = "opencode_db_seed_unreadable", "{msg}");
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .inspect_err(|_| warn("could not open opencode.db read-only for credential seeding"))
    .ok()?;
    let mut stmt = conn
        .prepare("SELECT integration_id, value FROM credential WHERE active = 1 ORDER BY integration_id, id")
        .inspect_err(|_| warn("could not query credential table in opencode.db for seeding")).ok()?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .inspect_err(|_| warn("could not iterate credentials from opencode.db for seeding"))
        .ok()?;
    let mut out = Map::new();
    for row in rows {
        let Ok((id, raw)) = row else {
            tracing::warn!(
                code = "opencode_db_seed_row_skipped",
                "skipped unreadable opencode.db row"
            );
            continue;
        };
        if !is_valid_provider_id(&id) {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            tracing::warn!(
                code = "opencode_db_seed_row_skipped",
                "skipped non-JSON opencode.db row"
            );
            continue;
        };
        if let Some(converted) = convert_db_credential(&parsed) {
            out.insert(id, converted);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn convert_db_credential(parsed: &Value) -> Option<Value> {
    let obj = parsed.as_object()?;
    match obj.get("type").and_then(Value::as_str)? {
        "key" | "api" => obj
            .get("key")
            .and_then(Value::as_str)
            .filter(|k| !k.trim().is_empty())
            .map(|k| json!({ "type": "api", "key": k })),
        "oauth" => {
            let (access, refresh) = (
                obj.get("access").and_then(Value::as_str)?,
                obj.get("refresh").and_then(Value::as_str)?,
            );
            let expires = obj
                .get("expires")
                .filter(|v| v.as_f64().is_some_and(f64::is_finite))?;
            if access.trim().is_empty() || refresh.trim().is_empty() {
                return None;
            }
            let mut entry = Map::from_iter([
                ("type".into(), json!("oauth")),
                ("access".into(), json!(access)),
                ("refresh".into(), json!(refresh)),
                ("expires".into(), expires.clone()),
            ]);
            for opt in ["accountId", "enterpriseUrl"] {
                if let Some(v) = obj
                    .get(opt)
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                {
                    entry.insert(opt.into(), json!(v));
                }
            }
            Some(Value::Object(entry))
        }
        "wellknown" => {
            let (k, t) = (
                obj.get("key").and_then(Value::as_str)?,
                obj.get("token").and_then(Value::as_str)?,
            );
            (!k.trim().is_empty() && !t.trim().is_empty())
                .then(|| json!({ "type": "wellknown", "key": k, "token": t }))
        }
        _ => None,
    }
}
