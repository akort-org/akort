//! Per-agent isolated XDG runtime homes, credential seeding, and environment sanitization for OpenCode.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::{agent_home_dir, ensure_agent_home_dir};
use akort_daemon_routing::routing::accounts::{
    resolve_and_verify_launch_home, verify_isolated_cli_home,
};
use akort_daemon_routing::routing::login_store::{CheckedDir, FolderRule, open_dir_below};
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
const OPENCODE_DATA_COMPONENTS: [&str; 3] = [".xdg", "data", "opencode"];
const OPENCODE_DATA_REL: &str = ".xdg/data/opencode";
const OPENCODE_DB_FILE: &str = "opencode.db";
const MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;
const STRIPPED_CONFIG_ENV_VARS: [&str; 2] = ["OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"];
const ISOLATED_HOME_ENV_VARS: [&str; 6] = [
    "HOME",
    "USERPROFILE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];

fn create_strict_private_subpath(base: &Path, parts: &[&str]) -> Result<PathBuf, PoolError> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use akort_daemon_containment::containment::{DirChainMode, open_private_dir_chain};
        let os_parts: Vec<&OsStr> = parts.iter().map(OsStr::new).collect();
        open_private_dir_chain(base, &os_parts, DirChainMode::CreateStrictPrivate)
            .map_err(launch_error)?;
    }
    let path = parts.iter().fold(base.to_path_buf(), |acc, p| acc.join(p));
    #[cfg(not(unix))]
    create_private_dir(&path)?;
    Ok(path)
}

pub(crate) fn ensure_xdg_home_dirs(home: &Path) -> std::io::Result<()> {
    let dirs = [".xdg/config", ".xdg/data", OPENCODE_DATA_REL, ".xdg/state", ".xdg/cache"];
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use akort_daemon_containment::containment::{DirChainMode, open_private_dir_chain};
        for dir in dirs {
            let parts: Vec<&OsStr> = Path::new(dir).components().map(|p| p.as_os_str()).collect();
            open_private_dir_chain(home, &parts, DirChainMode::CreateStrictPrivate)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        dirs.iter().try_for_each(|dir| std::fs::create_dir_all(home.join(dir)))
    }
}

pub(crate) fn apply_isolated_env(env: &mut BTreeMap<String, String>, runtime_home: &Path) {
    let remove_matching = |env: &mut BTreeMap<String, String>, names: &[&str]| -> Vec<String> {
        let matched: Vec<String> = env
            .keys()
            .filter(|k| names.iter().any(|n| k.eq_ignore_ascii_case(n)))
            .cloned()
            .collect();
        for key in &matched {
            env.remove(key);
        }
        matched
    };
    for key in remove_matching(env, &STRIPPED_CONFIG_ENV_VARS) {
        tracing::warn!(
            code = "opencode_config_env_stripped",
            env_var = %key,
            "stripped config override from opencode launch environment"
        );
    }
    remove_matching(env, &ISOLATED_HOME_ENV_VARS);
    let home = runtime_home.to_string_lossy().into_owned();
    env.insert("HOME".into(), home.clone());
    env.insert("USERPROFILE".into(), home);
    for (var, subdir) in XDG_HOME_DIRS {
        env.insert(var.into(), runtime_home.join(subdir).to_string_lossy().into_owned());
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
    resolve_and_verify_launch_home(daemon_state_dir, "opencode", account_key, None, extra_user_homes)
        .map_err(|reason| PoolError::LaunchRefused(format!("opencode: {reason}")))
}

pub(crate) fn expected_agent_runtime_home(
    daemon_state_dir: &Path,
    agent_id: &str,
) -> Result<PathBuf, PoolError> {
    let state = std::fs::canonicalize(daemon_state_dir).map_err(|err| {
        PoolError::LaunchRefused(format!("opencode: daemon state dir {}: {err}", daemon_state_dir.display()))
    })?;
    Ok(agent_home_dir(&state, agent_id).map_err(launch_error)?.join(AGENT_RUNTIME_SUBDIR))
}

fn verify_runtime_home_bounds(
    runtime_home: &Path,
    allowed_root: &Path,
    extra_user_homes: &[&Path],
) -> Result<(), PoolError> {
    verify_isolated_cli_home(runtime_home, extra_user_homes)
        .map_err(|reason| PoolError::LaunchRefused(format!("opencode: {reason}")))?;
    let canonical_root = std::fs::canonicalize(allowed_root).map_err(|err| {
        PoolError::LaunchRefused(format!("opencode: runtime root {}: {err}", allowed_root.display()))
    })?;
    let canonical_home = std::fs::canonicalize(runtime_home).map_err(|err| {
        PoolError::LaunchRefused(format!("opencode: runtime home {}: {err}", runtime_home.display()))
    })?;
    if !canonical_home.starts_with(&canonical_root) || canonical_home == canonical_root {
        return Err(PoolError::LaunchRefused(format!(
            "opencode: runtime home {} escapes {}",
            canonical_home.display(),
            canonical_root.display()
        )));
    }
    #[cfg(not(unix))]
    for user_home in extra_user_homes {
        if let Ok(canonical_user) = std::fs::canonicalize(user_home)
            && canonical_user.starts_with(&canonical_home)
        {
            return Err(PoolError::LaunchRefused(format!(
                "opencode: runtime home {} overlaps user home {}",
                canonical_home.display(),
                canonical_user.display()
            )));
        }
    }
    Ok(())
}

fn ensure_runtime_xdg(runtime_home: &Path) -> Result<(), PoolError> {
    ensure_xdg_home_dirs(runtime_home).map_err(|err| {
        PoolError::Launch(format!("opencode: creating XDG directories in {}: {err}", runtime_home.display()))
    })
}

pub(crate) fn prepare_agent_runtime_home(
    daemon_state_dir: &Path,
    agent_id: &str,
    extra_user_homes: &[&Path],
) -> Result<PathBuf, PoolError> {
    if std::fs::symlink_metadata(daemon_state_dir).is_err() {
        create_private_dir(daemon_state_dir)?;
    }
    let agent_home = ensure_agent_home_dir(daemon_state_dir, agent_id).map_err(launch_error)?;
    let runtime_home = create_strict_private_subpath(&agent_home, &[AGENT_RUNTIME_SUBDIR])?;
    let agent_home_root = agent_home.parent().unwrap_or(daemon_state_dir);
    verify_runtime_home_bounds(&runtime_home, agent_home_root, extra_user_homes)?;
    ensure_runtime_xdg(&runtime_home)?;
    Ok(runtime_home)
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
            let base = std::fs::canonicalize(dsd).map_err(|err| {
                PoolError::Launch(format!("opencode: daemon state dir {}: {err}", dsd.display()))
            })?;
            let home = create_strict_private_subpath(&base, &["opencode-shared", instance_id])?;
            (home.clone(), base.join("opencode-shared"), Some(home))
        }
        None => {
            let home = create_strict_private_subpath(instance_dir, &["runtime-home"])?;
            (home, instance_dir.to_path_buf(), None)
        }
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
    let target_dir = runtime_home.join(OPENCODE_DATA_REL);
    let seeded = match account_home {
        Some(acct_home) => read_account_auth_bytes(acct_home)?,
        None => None,
    };
    match seeded {
        Some(bytes) => akort_daemon_kernel::ipc::write_private_file(&target_dir, LOGIN_FILE, &bytes)
            .map(drop)
            .map_err(|err| PoolError::Launch(format!("opencode: seeding {LOGIN_FILE}: {err}"))),
        None => {
            let stale = target_dir.join(LOGIN_FILE);
            if let Ok(meta) = std::fs::symlink_metadata(&stale)
                && !meta.is_dir()
            {
                let _ = std::fs::remove_file(stale);
            }
            Ok(())
        }
    }
}

fn open_account_opencode_dir(account_home: &Path) -> Result<Option<CheckedDir>, PoolError> {
    if std::fs::symlink_metadata(account_home.join(".xdg")).is_err() {
        return Ok(None);
    }
    #[cfg(unix)]
    let uid = {
        use std::ffi::OsStr;
        use std::os::unix::fs::MetadataExt;
        use akort_daemon_containment::containment::{DirChainMode, open_private_dir_chain};
        open_private_dir_chain(account_home, &[OsStr::new(".xdg")], DirChainMode::VerifyPrivate)
            .map_err(launch_error)?;
        std::fs::symlink_metadata(account_home.join(".xdg"))
            .map_err(|err| PoolError::LaunchRefused(format!("opencode: cannot stat .xdg: {err}")))?
            .uid()
    };
    #[cfg(not(unix))]
    let uid = 0;
    open_dir_below(account_home, &OPENCODE_DATA_COMPONENTS, uid, FolderRule::ClosedToOthers)
        .map_err(|refused| PoolError::LaunchRefused(format!("opencode: {refused}")))
}

fn read_account_auth_bytes(account_home: &Path) -> Result<Option<Vec<u8>>, PoolError> {
    let Some(dir) = open_account_opencode_dir(account_home)? else {
        return Ok(None);
    };
    if let Some(file) = dir
        .open_file(Path::new(LOGIN_FILE))
        .map_err(|refused| PoolError::LaunchRefused(format!("opencode: {refused}")))?
    {
        let len = file
            .metadata()
            .map_err(|err| PoolError::LaunchRefused(format!("opencode: stat {LOGIN_FILE}: {err}")))?
            .len();
        if len > MAX_AUTH_FILE_BYTES {
            return Err(PoolError::LaunchRefused(format!("opencode: account {LOGIN_FILE} exceeds 1 MiB")));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        file.take(MAX_AUTH_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| PoolError::Launch(format!("opencode: reading {LOGIN_FILE}: {err}")))?;
        if bytes.len() as u64 > MAX_AUTH_FILE_BYTES {
            return Err(PoolError::LaunchRefused(format!("opencode: account {LOGIN_FILE} exceeds 1 MiB")));
        }
        return Ok(Some(bytes));
    }
    if dir
        .open_file(Path::new(OPENCODE_DB_FILE))
        .map_err(|refused| PoolError::LaunchRefused(format!("opencode: {refused}")))?
        .is_none()
    {
        return Ok(None);
    }
    Ok(read_credentials_from_opencode_db(&dir.path().join(OPENCODE_DB_FILE)))
}

fn read_credentials_from_opencode_db(db_path: &Path) -> Option<Vec<u8>> {
    let warn_db = |msg: &str| tracing::warn!(code = "opencode_db_seed_unreadable", "{msg}");
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .inspect_err(|_| warn_db("could not open opencode.db read-only for credential seeding"))
    .ok()?;
    let mut stmt = conn
        .prepare("SELECT integration_id, value FROM credential WHERE active = 1 ORDER BY integration_id, id")
        .inspect_err(|_| warn_db("could not query credential table in opencode.db for seeding"))
        .ok()?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .inspect_err(|_| warn_db("could not iterate credentials from opencode.db for seeding"))
        .ok()?;
    let mut out = Map::new();
    for row in rows {
        let Ok((integration_id, raw_value)) = row else {
            tracing::warn!(code = "opencode_db_seed_row_skipped", "skipped unreadable opencode.db row");
            continue;
        };
        if !is_valid_provider_id(&integration_id) {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&raw_value) else {
            tracing::warn!(code = "opencode_db_seed_row_skipped", "skipped non-JSON opencode.db row");
            continue;
        };
        if let Some(converted) = convert_db_credential(&parsed) {
            out.insert(integration_id, converted);
        }
    }
    (!out.is_empty()).then(|| serde_json::to_vec(&Value::Object(out)).ok()).flatten()
}

fn convert_db_credential(parsed: &Value) -> Option<Value> {
    let obj = parsed.as_object()?;
    match obj.get("type").and_then(Value::as_str)? {
        "key" | "api" => {
            let key = obj.get("key").and_then(Value::as_str)?;
            (!key.trim().is_empty()).then(|| json!({ "type": "api", "key": key }))
        }
        "oauth" => {
            let access = obj.get("access").and_then(Value::as_str)?;
            let refresh = obj.get("refresh").and_then(Value::as_str)?;
            let expires = obj.get("expires").filter(|v| v.as_f64().is_some_and(f64::is_finite))?;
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
                if let Some(val) = obj.get(opt).and_then(Value::as_str)
                    && !val.trim().is_empty()
                {
                    entry.insert(opt.into(), json!(val));
                }
            }
            Some(Value::Object(entry))
        }
        "wellknown" => {
            let key = obj.get("key").and_then(Value::as_str)?;
            let token = obj.get("token").and_then(Value::as_str)?;
            (!key.trim().is_empty() && !token.trim().is_empty())
                .then(|| json!({ "type": "wellknown", "key": key, "token": token }))
        }
        _ => None,
    }
}
