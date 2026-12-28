// SPDX-License-Identifier: AGPL-3.0-only
//! The `BROWSER` a login CLI gets on Linux: a script that opens the page in the user's own browser, not in the isolated home.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use akort_daemon_kernel::provider_catalog::{CatalogEntry, HomeContract, ProviderCatalog};

use super::login_process::{LoginEnv, ParentEnv};
use crate::containment::{DirChainMode, open_private_dir_chain};

const LAUNCHER_DIR: &str = "login-browser";
const LAUNCHER_FILE: &str = "open-url";

/// The user's own values, put back before the browser starts.
const RESTORED: [&str; 8] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
    "BROWSER",
];

/// `BROWSER` may list several commands with arguments and `%s`; `setsid` keeps a login timeout from killing the browser.
const OPEN_URL: &str = r#"
case ${1-} in http://*|https://*) url=$1 ;; *) exit 2 ;; esac
cd "$HOME" 2>/dev/null || cd /
exec </dev/null >/dev/null 2>&1
set -f
run() {
  command -v setsid && exec setsid "$@"
  exec "$@"
}
rest=${BROWSER:+$BROWSER:}
[ -n "$rest" ] && command -v "$BROWSER" && run "$BROWSER" "$url"
while [ -n "$rest" ]; do
  entry=${rest%%:*}
  rest=${rest#*:}
  placed=
  set --
  for word in $entry; do
    case $word in
      *%s*) set -- "$@" "${word%%%s*}$url${word#*%s}"; placed=1 ;;
      *) set -- "$@" "$word" ;;
    esac
  done
  [ $# -gt 0 ] || continue
  [ -n "$placed" ] || set -- "$@" "$url"
  command -v "$1" && run "$@"
done
run xdg-open "$url"
"#;

/// Builds the command that opens `url` via the `BROWSER` launcher in `env`.
pub(super) fn open_url_command(
    env: &LoginEnv,
    url: &str,
) -> Result<std::process::Command, &'static str> {
    let Some(browser) = env
        .iter()
        .rfind(|(key, _)| *key == "BROWSER")
        .map(|(_, value)| value.as_os_str())
        .filter(|value| !value.is_empty())
    else {
        tracing::warn!(
            code = "login_url_no_browser_launcher",
            "no browser launcher is available to open the sign-in link"
        );
        return Err("no browser launcher is available to open the sign-in link");
    };
    let mut cmd = std::process::Command::new(browser);
    cmd.arg(url)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (*key, value.as_os_str())));
    Ok(cmd)
}

/// Falls back to the user's own `BROWSER`, which then opens with the isolated home.
pub(super) fn browser(
    parent: ParentEnv<'_>,
    catalog: &ProviderCatalog,
    state_dir: &Path,
) -> Option<OsString> {
    match write_launcher(parent, catalog, state_dir) {
        Ok(launcher) => Some(launcher.into()),
        Err(reason) => {
            tracing::warn!(%reason, "no browser launcher for the sign-in; the browser may open an empty profile");
            parent("BROWSER")
        }
    }
}

fn write_launcher(
    parent: ParentEnv<'_>,
    catalog: &ProviderCatalog,
    state_dir: &Path,
) -> Result<PathBuf, String> {
    let dir = state_dir.join(LAUNCHER_DIR);
    // Programs split BROWSER on spaces and colons, and some expand `%s` in it.
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"/._-+@,=~".contains(b);
    if !dir.as_os_str().as_bytes().iter().all(plain) {
        return Err("the daemon folder's path does not fit in BROWSER".into());
    }
    if parent("HOME").is_none_or(|home| home.is_empty()) {
        return Err("the daemon has no HOME to restore".into());
    }
    let unsafe_home = |entry: &&CatalogEntry| !entry.home.is_shell_safe();
    if let Some(entry) = catalog.entries().iter().find(unsafe_home) {
        let provider = entry.meta.account_key;
        return Err(format!(
            "the home variable of {provider} is not a plain shell name"
        ));
    }
    open_private_dir_chain(
        state_dir,
        &[OsStr::new(LAUNCHER_DIR)],
        DirChainMode::CreateStrictPrivate,
    )
    .map_err(|error| error.to_string())?;
    let launcher = dir.join(LAUNCHER_FILE);
    // Renamed into place, so a sign-in never runs a half-written script of another one.
    let staged = dir.join(format!(".{LAUNCHER_FILE}.{}", uuid::Uuid::now_v7()));
    let written = write_private_script(&staged, &script(parent, catalog))
        .and_then(|()| fs::rename(&staged, &launcher));
    if let Err(error) = written {
        if let Err(error) = fs::remove_file(&staged)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %staged.display(), %error, "failed to remove a staged browser launcher");
        }
        return Err(format!("the launcher could not be written: {error}"));
    }
    Ok(launcher)
}

fn write_private_script(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o700))?;
    file.write_all(body)
}

fn script(parent: ParentEnv<'_>, catalog: &ProviderCatalog) -> Vec<u8> {
    let mut script = b"#!/bin/sh\n".to_vec();
    for entry in catalog.entries() {
        if let HomeContract::Env(name) = entry.home {
            script.extend_from_slice(format!("unset {name}\n").as_bytes());
        }
    }
    for key in RESTORED {
        match parent(key) {
            Some(value) => {
                script.extend_from_slice(format!("export {key}='").as_bytes());
                for byte in value.as_bytes() {
                    match byte {
                        b'\'' => script.extend_from_slice(br"'\''"),
                        byte => script.push(*byte),
                    }
                }
                script.extend_from_slice(b"'\n");
            }
            None => script.extend_from_slice(format!("unset {key}\n").as_bytes()),
        }
    }
    script.extend_from_slice(OPEN_URL.as_bytes());
    script
}
