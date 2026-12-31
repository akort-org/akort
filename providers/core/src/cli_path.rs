//! Extends the bare launchd `PATH` on macOS and resolves CLI binaries against an explicit `PATH`.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::cli_login::{check_runnable, executable_name, is_bare_name};

pub const LAUNCHD_DEFAULT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
pub const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(3);

const SYSTEM_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
const HOME_DIRS: &[&str] = &[
    ".local/bin",
    ".claude/local",
    ".opencode/bin",
    ".bun/bin",
    ".volta/bin",
    ".npm-global/bin",
];

const SHELL_PATH_BEGIN: &[u8] = b"__AKORT_LOGIN_PATH_BEGIN__";
const SHELL_PATH_END: &[u8] = b"__AKORT_LOGIN_PATH_END__";
const SHELL_PATH_CMD: &str =
    "printf '__AKORT_LOGIN_PATH_BEGIN__%s__AKORT_LOGIN_PATH_END__' \"$PATH\"";
const MAX_SHELL_OUTPUT: u64 = 64 * 1024;
const WAIT_POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCliPath {
    pub path: Option<OsString>,
    pub added: Vec<PathBuf>,
}

/// Extends `current_path` only when `macos` is true and it equals the bare launchd default.
pub fn resolve_cli_path(
    macos: bool,
    current_path: Option<&OsStr>,
    home: Option<&Path>,
    probe_login_shell: impl FnOnce() -> Option<OsString>,
) -> ResolvedCliPath {
    if !macos || current_path != Some(OsStr::new(LAUNCHD_DEFAULT_PATH)) {
        return ResolvedCliPath {
            path: current_path.map(OsStr::to_os_string),
            added: Vec::new(),
        };
    }

    let mut entries: Vec<PathBuf> = std::env::split_paths(LAUNCHD_DEFAULT_PATH).collect();
    let mut added = Vec::new();
    let mut push = |dir: PathBuf| {
        if dir.is_absolute() && !entries.contains(&dir) {
            entries.push(dir.clone());
            added.push(dir);
        }
    };

    for dir in SYSTEM_DIRS {
        let path = PathBuf::from(dir);
        if path.is_dir() {
            push(path);
        }
    }
    if let Some(home) = home {
        for rel in HOME_DIRS {
            let path = home.join(rel);
            if path.is_dir() {
                push(path);
            }
        }
    }
    if let Some(shell_path) = probe_login_shell() {
        for dir in std::env::split_paths(&shell_path) {
            if !dir.as_os_str().is_empty() {
                push(dir);
            }
        }
    }

    let path = match std::env::join_paths(&entries) {
        Ok(joined) => Some(joined),
        Err(error) => {
            tracing::warn!(
                code = "cli_path_join_failed",
                %error,
                "failed to join extended CLI PATH; keeping original PATH"
            );
            return ResolvedCliPath {
                path: current_path.map(OsStr::to_os_string),
                added: Vec::new(),
            };
        }
    };
    if !added.is_empty() {
        tracing::info!(added = ?added, "cli_path_extended");
    }
    ResolvedCliPath { path, added }
}

/// Computes the effective CLI `PATH` for the current platform, probing the owner's login shell if needed.
pub fn effective_cli_path(current_path: Option<&OsStr>, home: Option<&Path>) -> Option<OsString> {
    resolve_cli_path(cfg!(target_os = "macos"), current_path, home, || {
        let shell = std::env::var_os("SHELL")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/bin/zsh"));
        probe_login_shell_path(&shell, LOGIN_SHELL_TIMEOUT)
    })
    .path
}

/// Queries `shell` as a login shell for its `PATH`, killing and reaping its process group after `timeout`.
pub fn probe_login_shell_path(shell: &Path, timeout: Duration) -> Option<OsString> {
    let mut command = std::process::Command::new(shell);
    command
        .args(["-l", "-c", SHELL_PATH_CMD])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(
                code = "login_shell_path_unavailable",
                shell = %shell.display(),
                %error,
                "failed to spawn login shell for PATH"
            );
            return None;
        }
    };

    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        tracing::warn!(
            code = "login_shell_path_unavailable",
            shell = %shell.display(),
            "login shell stdout pipe missing"
        );
        return None;
    };

    // Never joined: a program the profile started may keep stdout open long after the shell is gone.
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("cli-path-shell".into())
        .spawn(move || {
            let _ = tx.send(read_to_marker(stdout.take(MAX_SHELL_OUTPUT)));
        });
    if reader.is_err() {
        kill_and_reap(&mut child);
        tracing::warn!(
            code = "login_shell_path_unavailable",
            shell = %shell.display(),
            "failed to start login shell reader thread"
        );
        return None;
    }

    let deadline = Instant::now() + timeout;
    let output = match rx.recv_timeout(timeout) {
        Ok(bytes) => bytes,
        Err(_) => {
            kill_and_reap(&mut child);
            tracing::warn!(
                code = "login_shell_path_unavailable",
                shell = %shell.display(),
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                "login shell timed out before printing PATH"
            );
            return None;
        }
    };

    let status = wait_until(&mut child, deadline);
    let Some(status) = status else {
        tracing::warn!(
            code = "login_shell_path_unavailable",
            shell = %shell.display(),
            timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            "login shell did not exit before deadline"
        );
        return None;
    };
    if !status.success() {
        tracing::warn!(
            code = "login_shell_path_unavailable",
            shell = %shell.display(),
            status = ?status.code(),
            "login shell exited unsuccessfully"
        );
        return None;
    }

    let Some(extracted) = extract_marked_path(&output) else {
        tracing::warn!(
            code = "login_shell_path_unavailable",
            shell = %shell.display(),
            "login shell output did not contain PATH marker"
        );
        return None;
    };
    Some(extracted)
}

/// Resolves `binary` to an absolute runnable path using `search_path` (or process `PATH`), returning `(binary, child_path)`.
pub fn resolve_launch_binary(
    cli_name: &str,
    binary: &Path,
    search_path: Option<&OsStr>,
) -> Result<(PathBuf, Option<String>), String> {
    let effective_path = search_path
        .map(OsStr::to_os_string)
        .or_else(|| std::env::var_os("PATH"));
    let child_path = effective_path
        .as_deref()
        .map(|path| path.to_string_lossy().into_owned());
    let shown = binary.display();
    if binary.as_os_str().is_empty() {
        return Err(format!("{cli_name}: configured binary path is empty"));
    }
    if !is_bare_name(binary) {
        let abs = std::path::absolute(binary)
            .map_err(|error| format!("{cli_name}: {shown} is not a usable path: {error}"))?;
        check_runnable(&abs).map_err(|reason| format!("{cli_name}: {reason}"))?;
        return Ok((abs, child_path));
    }
    let Some(search_path) = effective_path.as_deref() else {
        return Err(format!(
            "{cli_name}: binary {shown:?} could not be found (PATH is unset)"
        ));
    };
    let name = executable_name(binary);
    let found = std::env::split_paths(search_path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|candidate| check_runnable(candidate).is_ok());
    match found {
        Some(abs) => Ok((abs, child_path)),
        None => Err(format!(
            "{cli_name}: binary {shown:?} could not be found on PATH {}",
            search_path.to_string_lossy()
        )),
    }
}

/// Reads up to the end marker, or to the end of a shell that never prints it.
fn read_to_marker(mut stdout: impl Read) -> Vec<u8> {
    let mut output = Vec::new();
    let mut chunk = [0; 4096];
    while find_subslice(&output, SHELL_PATH_END).is_none() {
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => output.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    output
}

fn wait_until(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    kill_and_reap(child);
                    return None;
                }
                std::thread::sleep(remaining.min(WAIT_POLL));
            }
            Err(_) => {
                kill_and_reap(child);
                return None;
            }
        }
    }
}

fn kill_and_reap(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(raw) = i32::try_from(child.id())
        && let Some(group) = rustix::process::Pid::from_raw(raw)
    {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn extract_marked_path(output: &[u8]) -> Option<OsString> {
    let start = find_subslice(output, SHELL_PATH_BEGIN)? + SHELL_PATH_BEGIN.len();
    let end = find_subslice(&output[start..], SHELL_PATH_END)?;
    let slice = &output[start..start + end];
    if slice.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(OsString::from_vec(slice.to_vec()))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(slice).ok().map(OsString::from)
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(all(test, unix))]
#[path = "cli_path_tests.rs"]
mod tests;
