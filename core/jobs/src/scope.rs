//! The systemd scope of a job. Its name comes from the job's id alone, and nothing else is ever ended.

use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use crate::cgroup::{self, Group};
use crate::job::JobId;

mod run;
#[cfg(test)]
mod tests;

pub use run::{StartedJob, Waited};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
/// Where systemd puts a user's scopes anyway; fixed, so that the name alone says where the scope is.
const SLICE: &str = "app.slice";
const TOOL_DIRS: [&str; 3] = ["/usr/bin", "/bin", "/run/current-system/sw/bin"];
const CALL_LIMIT: Duration = Duration::from_secs(5);
const END_LIMIT: Duration = Duration::from_secs(5);
const START_LIMIT: Duration = Duration::from_secs(60);

/// Why no job can run on this computer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{missing}: {detail}")]
pub struct Unavailable {
    pub missing: &'static str,
    pub detail: String,
}

fn missing<E: std::fmt::Display>(missing: &'static str) -> impl FnOnce(E) -> Unavailable {
    move |error| Unavailable {
        missing,
        detail: error.to_string(),
    }
}

/// What jobs need of this computer.
#[derive(Debug, Clone)]
pub struct Host {
    pub(crate) systemd_run: PathBuf,
    pub(crate) sh: PathBuf,
    /// The user manager's own group.
    pub(crate) manager: PathBuf,
    pub(crate) meminfo: PathBuf,
    pub(crate) end_limit: Duration,
    /// How long systemd may take to make a scope.
    pub(crate) start_limit: Duration,
}

impl Host {
    /// Asks the user's systemd; takes some milliseconds, at most 5 s.
    pub fn probe() -> Result<Self, Unavailable> {
        std::fs::metadata(Path::new(CGROUP_ROOT).join("cgroup.controllers"))
            .map_err(missing("cgroup v2"))?;
        let systemd_run = tool("systemd-run")?;
        let systemctl = tool("systemctl")?;
        let sh = tool("sh")?;
        let answer = output(Command::new(systemctl).args([
            "--user",
            "show",
            "--property=ControlGroup",
            "--value",
        ]))
        .map_err(missing("systemd user session"))?;
        let manager = manager_group(&answer)?;
        Ok(Self {
            systemd_run,
            sh,
            manager,
            meminfo: "/proc/meminfo".into(),
            end_limit: END_LIMIT,
            start_limit: START_LIMIT,
        })
    }

    pub(crate) fn scope_dir(&self, id: &JobId) -> PathBuf {
        self.manager.join(SLICE).join(id.scope_name())
    }

    /// The job's own scope; `None`: there is none.
    pub(crate) fn scope(&self, id: &JobId) -> io::Result<Option<Group>> {
        // Without the manager's group a missing scope would prove nothing.
        std::fs::metadata(&self.manager)?;
        Group::open(&self.scope_dir(id))
    }
}

fn tool(name: &'static str) -> Result<PathBuf, Unavailable> {
    let search = std::env::var_os("PATH").unwrap_or_default();
    TOOL_DIRS
        .iter()
        .map(PathBuf::from)
        .chain(std::env::split_paths(&search).filter(|dir| dir.is_absolute()))
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .ok_or_else(|| missing(name)("not found in the system folders or PATH"))
}

/// From the answer of `systemctl show`.
fn manager_group(answer: &str) -> Result<PathBuf, Unavailable> {
    match answer.trim().strip_prefix('/') {
        Some(group) if !group.is_empty() => Ok(Path::new(CGROUP_ROOT).join(group)),
        _ => Err(missing("systemd user session")(
            "it has no group of its own",
        )),
    }
}

/// Standard output of a command that must succeed in time. For short outputs: the pipe is read after the exit.
fn output(command: &mut Command) -> io::Result<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if !has_exited(&exit_handle(&child)?, CALL_LIMIT)? {
        child.kill()?;
        child.wait()?;
        return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer in 5 s"));
    }
    let status = child.wait()?;
    if !status.success() {
        let said = read_pipe(child.stderr)?;
        return Err(io::Error::other(format!("{status}: {}", said.trim())));
    }
    read_pipe(child.stdout)
}

fn read_pipe(pipe: Option<impl Read>) -> io::Result<String> {
    let mut text = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut text)?;
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Readable once the child has exited. The child is not reaped yet, so its number cannot belong to another process.
fn exit_handle(child: &Child) -> io::Result<OwnedFd> {
    let pid = i32::try_from(child.id()).map_err(io::Error::other)?;
    let pid = Pid::from_raw(pid).ok_or_else(|| io::Error::other("a child without a number"))?;
    Ok(pidfd_open(pid, PidfdFlags::empty())?)
}

fn has_exited(handle: &OwnedFd, limit: Duration) -> io::Result<bool> {
    let mut exited = [PollFd::new(handle, PollFlags::IN)];
    cgroup::poll_until(&mut exited, Some(Instant::now() + limit))
}
