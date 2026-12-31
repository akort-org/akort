//! Runtime homes and account logins, reached only through private folders that no link leads out of.

use std::ffi::OsStr;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::{
    DirChainMode, agent_home_dir, ensure_agent_home_dir, open_private_dir_chain,
};
use akort_providers::pool::PoolError;
use akort_providers::private_dir::{
    LeafPerm, open_pinned_dir_with_leaf, open_pinned_private_dir, remove_file_at,
    write_private_file_at,
};

use super::{
    AGENT_RUNTIME_SUBDIR, OPENCODE_DATA_COMPONENTS, account_dir_hash, refuse,
    verify_runtime_home_bounds,
};
use crate::auth::LOGIN_FILE;
use crate::login_store::{holds_login, read_account_auth_at};
use crate::{create_private_dir, launch_error};

const XDG_CHAINS: [&[&str]; 4] = [
    &[".xdg", "config"],
    &OPENCODE_DATA_COMPONENTS,
    &[".xdg", "state"],
    &[".xdg", "cache"],
];

pub(super) fn create_strict_private_subpath(
    base: &Path,
    parts: &[&str],
) -> Result<PathBuf, PoolError> {
    let names: Vec<&OsStr> = parts.iter().map(OsStr::new).collect();
    open_private_dir_chain(base, &names, DirChainMode::CreateStrictPrivate)
        .map_err(launch_error)?;
    Ok(parts.iter().fold(base.to_path_buf(), |acc, p| acc.join(p)))
}

pub(crate) fn ensure_xdg_home_dirs(home: &Path) -> std::io::Result<()> {
    for parts in XDG_CHAINS {
        let names: Vec<&OsStr> = parts.iter().map(OsStr::new).collect();
        open_private_dir_chain(home, &names, DirChainMode::CreateStrictPrivate)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
    }
    Ok(())
}

pub(super) fn ensure_runtime_xdg(runtime_home: &Path) -> Result<(), PoolError> {
    for parts in XDG_CHAINS {
        open_pinned_private_dir(runtime_home, parts, true)?;
    }
    Ok(())
}

pub(crate) fn expected_agent_runtime_home(
    daemon_state_dir: &Path,
    agent_id: &str,
    account_key: &str,
) -> Result<PathBuf, PoolError> {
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

pub(crate) fn prepare_agent_runtime_home(
    daemon_state_dir: &Path,
    agent_id: &str,
    account_key: &str,
    extra_user_homes: &[&Path],
) -> Result<PathBuf, PoolError> {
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

pub(crate) fn seed_runtime_credentials(
    account_home: Option<&Path>,
    runtime_home: &Path,
) -> Result<(), PoolError> {
    ensure_runtime_xdg(runtime_home)?;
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

pub(crate) fn open_account_opencode_dir(account_home: &Path) -> Result<Option<OwnedFd>, PoolError> {
    open_pinned_dir_with_leaf(
        account_home,
        &OPENCODE_DATA_COMPONENTS,
        false,
        LeafPerm::ClosedToOthers,
    )
}

pub(crate) fn read_account_auth_bytes(account_home: &Path) -> Result<Option<Vec<u8>>, PoolError> {
    match open_account_opencode_dir(account_home)? {
        Some(dir_fd) => read_account_auth_at(dir_fd.as_fd()),
        None => Ok(None),
    }
}

pub(super) fn account_holds_login(account_home: &Path) -> Result<bool, PoolError> {
    match open_account_opencode_dir(account_home)? {
        Some(dir_fd) => Ok(holds_login(dir_fd.as_fd())?),
        None => Ok(false),
    }
}
