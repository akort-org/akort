// SPDX-License-Identifier: AGPL-3.0-only
//! The provider's own login CLI as a process: what it inherits, where it writes, and how it is stopped.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use super::{LocalLoginCommand, LocalLoginOutcome, home_env};

/// The only parent variables a login CLI inherits on every platform; credentials never pass.
pub(super) const LOGIN_ENV_ALLOWLIST: [&str; 6] =
    ["PATH", "LANG", "LC_ALL", "TERM", "TZ", "TMPDIR"];

/// What a Linux process needs to reach the desktop its browser opens on.
pub(super) const LOGIN_DISPLAY_ENV: &[&str] = if cfg!(target_os = "linux") {
    &[
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
    ]
} else {
    &[]
};

/// Each XDG base dir a login CLI writes under its isolated home.
const LOGIN_XDG_DIRS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", ".xdg/config"),
    ("XDG_DATA_HOME", ".xdg/data"),
    ("XDG_STATE_HOME", ".xdg/state"),
    ("XDG_CACHE_HOME", ".xdg/cache"),
];

/// Looks up one variable of the daemon's own environment.
pub(super) type ParentEnv<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// Everything a login CLI finds in its environment.
#[doc(hidden)]
pub type LoginEnv = Vec<(&'static str, OsString)>;

#[doc(hidden)]
pub fn make_login_dirs(home: &Path) -> std::io::Result<()> {
    LOGIN_XDG_DIRS
        .iter()
        .try_for_each(|(_, dir)| std::fs::create_dir_all(home.join(dir)))
}

/// Blocking: on Linux it also writes the browser launcher under `state_dir`, which must be canonical.
#[doc(hidden)]
pub fn login_env(parent: ParentEnv<'_>, provider: &str, home: &Path, state_dir: &Path) -> LoginEnv {
    let mut env: LoginEnv = LOGIN_ENV_ALLOWLIST
        .iter()
        .chain(LOGIN_DISPLAY_ENV)
        .filter_map(|key| Some((*key, parent(key)?)))
        .collect();
    env.push(("HOME", home.into()));
    env.extend(home_env(provider).map(|key| (key, home.into())));
    env.extend(LOGIN_XDG_DIRS.map(|(key, dir)| (key, home.join(dir).into())));
    #[cfg(target_os = "linux")]
    env.extend(super::browser_launcher::browser(parent, state_dir).map(|run| ("BROWSER", run)));
    #[cfg(not(target_os = "linux"))]
    let _ = state_dir;
    env
}

#[doc(hidden)]
pub async fn spawn_login(
    command: &LocalLoginCommand,
    env: LoginEnv,
    home: &Path,
    timeout: Duration,
) -> LocalLoginOutcome {
    let mut cli = tokio::process::Command::new(&command.binary);
    cli.args(&command.args)
        .current_dir(home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .env_clear()
        .envs(env);
    #[cfg(unix)]
    cli.process_group(0);
    let Ok(mut child) = cli.spawn() else {
        return LocalLoginOutcome::SpawnFailed;
    };
    let mut group = ProcessGroupGuard(child.id());
    let outcome = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(exit)) if exit.success() => LocalLoginOutcome::Succeeded,
        Ok(Ok(exit)) => LocalLoginOutcome::Failed {
            exit_code: exit.code(),
        },
        Ok(Err(_)) => {
            if matches!(child.try_wait(), Ok(None)) {
                group.kill();
                let _ = child.wait().await;
            }
            LocalLoginOutcome::Failed { exit_code: None }
        }
        Err(_) => {
            group.kill();
            let _ = child.wait().await;
            LocalLoginOutcome::TimedOut
        }
    };
    group.disarm();
    outcome
}

/// SIGKILLs a login CLI's whole process group (it leads it) only while the leader is unreaped, so its pgid cannot be recycled.
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn kill(&self) {
        #[cfg(unix)]
        if let Some(group) = self
            .0
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        #[cfg(not(unix))]
        let _ = self.0;
    }

    /// The leader was reaped (or may have been), so its pid is no longer ours to signal.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(all(test, unix))]
mod tests;
