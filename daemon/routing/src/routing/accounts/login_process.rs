// SPDX-License-Identifier: AGPL-3.0-only
//! The provider's own login CLI as a process: what it inherits, where it writes, and how it is stopped.

use std::ffi::OsString;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use akort_daemon_kernel::login_files::LoginStyle;
use akort_daemon_kernel::provider_catalog::{HomeContract, ProviderCatalog};
use tokio::process::{ChildStdin, ChildStdout};

use super::{AccountError, LocalLoginCommand, LocalLoginConfig, LocalLoginOutcome, login_config};
use crate::routing::provider_port::AccountProviders;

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

/// A command that opens nothing; without any `BROWSER`, `xdg-open` would look for one itself.
const NO_BROWSER: &str = "false";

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
pub fn make_login_dirs(home: &Path, layout_folder: &[&str]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;

        use crate::containment::{DirChainMode, open_private_dir_chain};

        for (_, dir) in LOGIN_XDG_DIRS {
            let parts: Vec<&OsStr> = Path::new(dir)
                .components()
                .map(|part| part.as_os_str())
                .collect();
            open_private_dir_chain(home, &parts, DirChainMode::CreateStrictPrivate)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
        }
        if !layout_folder.is_empty() {
            let parts: Vec<&OsStr> = layout_folder.iter().map(OsStr::new).collect();
            open_private_dir_chain(home, &parts, DirChainMode::CreateStrictPrivate)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        LOGIN_XDG_DIRS
            .iter()
            .try_for_each(|(_, dir)| std::fs::create_dir_all(home.join(dir)))?;
        if !layout_folder.is_empty() {
            let target = layout_folder
                .iter()
                .fold(home.to_path_buf(), |path, part| path.join(part));
            std::fs::create_dir_all(target)?;
        }
        Ok(())
    }
}

/// Whether `provider` has a sign-in on the daemon at `dir_key`; an override set there decides alone.
#[doc(hidden)]
pub fn offers_login(dir_key: &Path, catalog: &ProviderCatalog, provider: &str) -> bool {
    offers_login_with(login_config(dir_key).as_ref(), catalog, provider)
}

/// [`offers_login`] for an override that was read already.
#[doc(hidden)]
pub fn offers_login_with(
    config: Option<&LocalLoginConfig>,
    catalog: &ProviderCatalog,
    provider: &str,
) -> bool {
    match config {
        Some(config) => config.commands.contains_key(provider),
        None => catalog
            .by_account(provider)
            .is_some_and(|entry| entry.capabilities.browser_login()),
    }
}

/// The sign-in CLI for `home`, from the override alone when there is one. `None`: the provider has none; `Some(Err)`: why it cannot run here.
#[doc(hidden)]
pub fn login_command(
    config: Option<&LocalLoginConfig>,
    providers: &dyn AccountProviders,
    provider: &str,
    home: &Path,
) -> Option<Result<LocalLoginCommand, String>> {
    match config {
        Some(config) => config.commands.get(provider).cloned().map(Ok),
        None => providers.login_command(provider, home),
    }
}

/// Blocking: on Linux it also writes the browser launcher under `state_dir`, which must be canonical. Refuses a provider the catalog does not name; a `PasteCode` sign-in gets no desktop and no browser.
#[doc(hidden)]
pub fn login_env(
    parent: ParentEnv<'_>,
    catalog: &ProviderCatalog,
    provider: &str,
    style: Option<LoginStyle>,
    home: &Path,
    state_dir: &Path,
) -> Result<LoginEnv, AccountError> {
    let entry = catalog
        .by_account(provider)
        .ok_or_else(|| AccountError::Invalid {
            field: "provider",
            reason: format!("{provider:?} is not a provider of this host"),
        })?;
    let owner_opens_page = match style {
        Some(LoginStyle::PasteCode { .. }) => true,
        Some(LoginStyle::OpensBrowser | LoginStyle::OpensPrintedUrl { .. }) | None => false,
    };
    let display = match owner_opens_page {
        true => &[],
        false => LOGIN_DISPLAY_ENV,
    };
    let mut env: LoginEnv = LOGIN_ENV_ALLOWLIST
        .iter()
        .chain(display)
        .filter_map(|key| Some((*key, parent(key)?)))
        .collect();
    env.push(("HOME", home.into()));
    match entry.home {
        HomeContract::Env(name) => env.push((name, home.into())),
        HomeContract::None | HomeContract::Argument(_) | HomeContract::Xdg => {}
    }
    env.extend(LOGIN_XDG_DIRS.map(|(key, dir)| (key, home.join(dir).into())));
    if owner_opens_page {
        env.push(("BROWSER", NO_BROWSER.into()));
        return Ok(env);
    }
    #[cfg(target_os = "linux")]
    env.extend(
        super::browser_launcher::browser(parent, catalog, state_dir).map(|run| ("BROWSER", run)),
    );
    #[cfg(not(target_os = "linux"))]
    let _ = state_dir;
    Ok(env)
}

/// Opens `url` in the user's browser without blocking; only safe `https://` URLs are accepted and the URL is never logged or quoted in errors.
#[doc(hidden)]
pub fn open_login_url(env: &LoginEnv, url: &str) -> Result<(), &'static str> {
    if !is_safe_login_url(url) {
        return Err("the sign-in link must be an https URL");
    }
    let cmd = browser_open_command(env, url)?;
    spawn_detached(cmd)
}

fn is_safe_login_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() > "https://".len()
        && !url
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'"' | b'\'' | b'`'))
        && !url.chars().any(char::is_whitespace)
}

fn browser_open_command(
    env: &LoginEnv,
    url: &str,
) -> Result<std::process::Command, &'static str> {
    #[cfg(target_os = "linux")]
    {
        super::browser_launcher::open_url_command(env, url)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = env;
        let mut cmd = std::process::Command::new("open");
        cmd.arg(url);
        Ok(cmd)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = env;
        let mut cmd = std::process::Command::new("rundll32.exe");
        cmd.args(["url.dll,FileProtocolHandler", url]);
        Ok(cmd)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (env, url);
        Err("opening a browser link is not supported on this platform")
    }
}

fn check_immediate_exit(
    result: std::io::Result<Option<std::process::ExitStatus>>,
) -> Result<bool, &'static str> {
    match result {
        Ok(Some(status)) if !status.success() => {
            tracing::warn!(
                code = "login_browser_launcher_failed",
                exit_code = ?status.code(),
                "the browser launcher exited unsuccessfully"
            );
            Err("the browser launcher failed to open the sign-in link")
        }
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(error) => {
            tracing::warn!(
                code = "login_browser_reaper_failed",
                %error,
                "failed to inspect browser launcher status"
            );
            Ok(false)
        }
    }
}

fn log_browser_launcher_exit(result: std::io::Result<std::process::ExitStatus>) {
    match result {
        Ok(status) if status.success() => {}
        Ok(status) => tracing::warn!(
            code = "login_browser_launcher_failed",
            exit_code = ?status.code(),
            "the browser launcher exited unsuccessfully"
        ),
        Err(error) => tracing::warn!(
            code = "login_browser_reaper_failed",
            %error,
            "failed to wait for browser launcher"
        ),
    }
}

fn spawn_detached(mut cmd: std::process::Command) -> Result<(), &'static str> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let spawn_failed = |error: std::io::Error| {
        tracing::warn!(
            code = "login_url_open_failed",
            %error,
            "failed to open browser for sign-in link"
        );
        "the browser could not be opened for the sign-in link"
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let mut child = tokio::process::Command::from(cmd)
                .spawn()
                .map_err(spawn_failed)?;
            if check_immediate_exit(child.try_wait())? {
                return Ok(());
            }
            handle.spawn(async move {
                log_browser_launcher_exit(child.wait().await);
            });
            Ok(())
        }
        Err(_) => {
            let mut child = cmd.spawn().map_err(spawn_failed)?;
            if check_immediate_exit(child.try_wait())? {
                return Ok(());
            }
            reap_browser_child_sync(child, |task| {
                std::thread::Builder::new()
                    .name("akort-login-browser-reap".into())
                    .spawn(task)
            })
        }
    }
}

fn reap_browser_child_sync<F>(child: std::process::Child, spawn: F) -> Result<(), &'static str>
where
    F: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<std::thread::JoinHandle<()>>,
{
    let child = std::sync::Arc::new(parking_lot::Mutex::new(Some(child)));
    let handle = std::sync::Arc::clone(&child);
    let task = Box::new(move || {
        if let Some(mut child) = handle.lock().take() {
            log_browser_launcher_exit(child.wait());
        }
    });
    if let Err(error) = spawn(task) {
        tracing::warn!(
            code = "login_browser_reaper_failed",
            %error,
            "failed to spawn browser launcher reaper thread"
        );
        if let Some(mut child) = child.lock().take() {
            let _ = child.kill();
            if let Err(wait_error) = child.wait() {
                tracing::warn!(
                    code = "login_browser_reaper_failed",
                    error = %wait_error,
                    "failed to reap browser launcher after reaper spawn failed"
                );
            }
        }
        return Err("the browser launcher could not be tracked");
    }
    Ok(())
}

/// Talks to a login CLI over its stdin and stdout. An error is why the sign-in fails at once, so it must quote nothing the CLI printed.
#[doc(hidden)]
pub type LoginTalk<'a> = Box<
    dyn FnOnce(
            ChildStdin,
            ChildStdout,
        ) -> Pin<Box<dyn Future<Output = Result<(), &'static str>> + Send + 'a>>
        + Send
        + 'a,
>;

/// Without a `talk` the CLI has no stdin and stdout; its stderr is dropped always.
#[doc(hidden)]
pub async fn spawn_login(
    command: &LocalLoginCommand,
    env: LoginEnv,
    home: &Path,
    timeout: Duration,
    talk: Option<LoginTalk<'_>>,
) -> LocalLoginOutcome {
    let talks = talk.is_some();
    let pipe = || match talks {
        true => Stdio::piped(),
        false => Stdio::null(),
    };
    let mut cli = tokio::process::Command::new(&command.binary);
    cli.args(&command.args)
        .current_dir(home)
        .stdin(pipe())
        .stdout(pipe())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env_clear()
        .envs(env);
    #[cfg(unix)]
    cli.process_group(0);
    let Ok(mut child) = cli.spawn() else {
        return LocalLoginOutcome::SpawnFailed;
    };
    let mut group = ProcessGroupGuard(child.id());
    let pipes = child.stdin.take().zip(child.stdout.take());
    let talking = talk.zip(pipes).map(|(talk, (to, from))| talk(to, from));
    let outcome = match tokio::time::timeout(timeout, talk_until_exit(&mut child, talking)).await {
        Ok(Ok(Ok(exit))) if exit.success() => LocalLoginOutcome::Succeeded,
        Ok(Ok(Ok(exit))) => LocalLoginOutcome::Failed {
            exit_code: exit.code(),
        },
        Ok(Ok(Err(_))) => {
            if matches!(child.try_wait(), Ok(None)) {
                group.kill();
                let _ = child.wait().await;
            }
            LocalLoginOutcome::Failed { exit_code: None }
        }
        Ok(Err(reason)) => {
            group.kill();
            let _ = child.wait().await;
            LocalLoginOutcome::Refused {
                reason: reason.into(),
            }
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

/// The exit ends the talk, because a process the CLI left behind may hold its stdout open.
async fn talk_until_exit(
    child: &mut tokio::process::Child,
    talking: Option<impl Future<Output = Result<(), &'static str>>>,
) -> Result<std::io::Result<std::process::ExitStatus>, &'static str> {
    if let Some(talking) = talking {
        tokio::select! {
            biased;
            talked = talking => talked?,
            exit = child.wait() => return Ok(exit),
        }
    }
    Ok(child.wait().await)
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
