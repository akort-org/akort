//! Per-agent isolated XDG runtime homes, credential seeding, and environment sanitization for OpenCode.

#[cfg(unix)]
#[path = "home/unix.rs"]
mod platform;
#[cfg(not(unix))]
#[path = "home/unsupported.rs"]
mod platform;
#[cfg(unix)]
mod reimport;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_daemon_routing::routing::accounts::{
    resolve_and_verify_launch_home, verify_isolated_cli_home,
};
use akort_providers::pool::PoolError;

use crate::create_private_dir;
use crate::provider::KEYLESS;

#[cfg(not(unix))]
pub(crate) use platform::forget_imported_login;
#[cfg(unix)]
pub(crate) use platform::open_account_opencode_dir;
use platform::{account_holds_login, create_strict_private_subpath, ensure_runtime_xdg};
pub(crate) use platform::{
    ensure_xdg_home_dirs, expected_agent_runtime_home, prepare_agent_runtime_home,
    read_account_auth_bytes, seed_runtime_credentials,
};
#[cfg(unix)]
pub(crate) use reimport::forget_imported_login;

pub(crate) const XDG_HOME_DIRS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", ".xdg/config"),
    ("XDG_DATA_HOME", ".xdg/data"),
    ("XDG_STATE_HOME", ".xdg/state"),
    ("XDG_CACHE_HOME", ".xdg/cache"),
];
#[cfg(any(unix, test))]
pub(crate) const AGENT_RUNTIME_SUBDIR: &str = "opencode-xdg";
pub(crate) const OPENCODE_DATA_COMPONENTS: [&str; 3] = [".xdg", "data", "opencode"];
/// The last is the second name of [`ENV_NO_PROJECT_SETTINGS`] and would go before it.
const STRIPPED_CONFIG_ENV_VARS: [&str; 3] = [
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_DIR",
    "OPENCODE_CONFIG_PROJECT_DISABLE",
];
/// No settings of the project count, nor of a folder above it. Its texts are named in Akort's own settings.
pub(crate) const ENV_NO_PROJECT_SETTINGS: &str = "OPENCODE_DISABLE_PROJECT_CONFIG";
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

#[cfg(any(unix, test))]
pub(crate) fn account_dir_hash(account_key: &str) -> String {
    crate::digest_hex(&[account_key])[..16].to_owned()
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
    env.insert(ENV_NO_PROJECT_SETTINGS.into(), "1".into());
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

/// Every launch of the account without a login asks this first: with a login in its home it would spend that login unasked.
pub(crate) fn refuse_keyless_with_login(
    account_key: &str,
    account_home: Option<&Path>,
) -> Result<(), PoolError> {
    let Some(home) = account_home.filter(|_| account_key == KEYLESS.account_id) else {
        return Ok(());
    };
    match account_holds_login(home)? {
        false => Ok(()),
        true => Err(refuse(format!(
            "{} must have no login, but somebody signed in to its home {}; add that login as an account of its own",
            KEYLESS.label,
            home.display()
        ))),
    }
}
