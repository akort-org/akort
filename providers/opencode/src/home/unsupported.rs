//! Without Unix private folders no login is read or seeded, so every such launch is refused.

use std::path::{Path, PathBuf};

use akort_providers::pool::PoolError;

use super::{OPENCODE_DATA_COMPONENTS, refuse};
use crate::create_private_dir;

fn unix_required() -> PoolError {
    refuse("isolated runtime homes require Unix private directory enforcement")
}

pub(super) fn create_strict_private_subpath(
    base: &Path,
    parts: &[&str],
) -> Result<PathBuf, PoolError> {
    let path = parts.iter().fold(base.to_path_buf(), |acc, p| acc.join(p));
    create_private_dir(&path)?;
    Ok(path)
}

pub(crate) fn ensure_xdg_home_dirs(home: &Path) -> std::io::Result<()> {
    let chains: [&[&str]; 4] = [
        &[".xdg", "config"],
        &OPENCODE_DATA_COMPONENTS,
        &[".xdg", "state"],
        &[".xdg", "cache"],
    ];
    for parts in chains {
        std::fs::create_dir_all(parts.iter().fold(home.to_path_buf(), |acc, p| acc.join(p)))?;
    }
    Ok(())
}

pub(super) fn ensure_runtime_xdg(_: &Path) -> Result<(), PoolError> {
    Err(unix_required())
}

pub(crate) fn expected_agent_runtime_home(
    _: &Path,
    _: &str,
    _: &str,
) -> Result<PathBuf, PoolError> {
    Err(unix_required())
}

pub(crate) fn prepare_agent_runtime_home(
    _: &Path,
    _: &str,
    _: &str,
    _: &[&Path],
) -> Result<PathBuf, PoolError> {
    Err(unix_required())
}

pub(crate) fn forget_imported_login(_: &Path) -> Result<(), PoolError> {
    Err(unix_required())
}

pub(crate) fn seed_runtime_credentials(_: Option<&Path>, _: &Path) -> Result<(), PoolError> {
    Err(unix_required())
}

pub(crate) fn read_account_auth_bytes(_: &Path) -> Result<Option<Vec<u8>>, PoolError> {
    Err(unix_required())
}

pub(super) fn account_holds_login(_: &Path) -> Result<bool, PoolError> {
    Err(unix_required())
}
