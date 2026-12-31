//! The process a host was started as. Under bubblewrap that is not the agent but its parent, which ends with it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_providers::pool::{NotRun, PoolError};
use akort_providers::shared_host::HostProof;
use tokio::process::{Child, Command};

#[cfg(unix)]
type InfoPipe = std::os::fd::OwnedFd;
#[cfg(not(unix))]
type InfoPipe = std::convert::Infallible;

/// Where bubblewrap writes which process the agent is.
#[cfg(unix)]
const INFO_FD: i32 = 3;
const MAX_INFO_BYTES: u64 = 4096;
const MAX_REASON_CHARS: usize = 512;

pub(crate) struct AgentProcess {
    child: Child,
    /// `child` is bubblewrap, and signals to it would not reach the agent.
    wrapped: bool,
    /// `systemd-run` ran in front of bubblewrap.
    placed: bool,
    info: Option<InfoPipe>,
    /// The agent's pid and start identity, once known.
    agent: Option<(u32, String)>,
    /// The pid bubblewrap named, also when its identity could not be read.
    named: Option<u32>,
    /// Bubblewrap did not answer in time, so an agent nobody named may exist.
    unanswered: bool,
}

impl AgentProcess {
    pub(crate) fn spawn(mut command: Command) -> std::io::Result<Self> {
        Ok(Self {
            child: command.spawn()?,
            wrapped: false,
            placed: false,
            info: None,
            agent: None,
            named: None,
            unanswered: false,
        })
    }

    /// `command` ends with bubblewrap, and `args` start with its own options.
    #[cfg(unix)]
    pub(crate) fn spawn_wrapped(
        mut command: Command,
        args: &[String],
        placed: bool,
    ) -> std::io::Result<Self> {
        use command_fds::{CommandFdExt, FdMapping};

        let (info, parent_fd) = std::io::pipe()?;
        command
            .arg("--info-fd")
            .arg(INFO_FD.to_string())
            .args(args)
            .fd_mappings(vec![FdMapping {
                parent_fd: parent_fd.into(),
                child_fd: INFO_FD,
            }])
            .map_err(std::io::Error::other)?;
        Ok(Self {
            child: command.spawn()?,
            wrapped: true,
            placed,
            info: Some(info.into()),
            agent: None,
            named: None,
            unanswered: false,
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn spawn_wrapped(
        _command: Command,
        _args: &[String],
        _placed: bool,
    ) -> std::io::Result<Self> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    /// The agent's own pid and start identity.
    pub(crate) async fn identify(&mut self, timeout: Duration) -> Result<(u32, String), PoolError> {
        #[cfg(unix)]
        let pid = match self.info.take() {
            Some(info) => tokio::time::timeout(timeout, wrapped_pid(info))
                .await
                .unwrap_or_else(|_| {
                    self.unanswered = true;
                    Err(std::io::ErrorKind::TimedOut.into())
                })
                .map(Some)
                .map_err(|error| {
                    PoolError::LaunchRefused(format!("acp: bubblewrap named no agent: {error}"))
                })?,
            None => self.child.id(),
        };
        #[cfg(not(unix))]
        let pid = {
            let _ = timeout;
            let _ = self.info.take();
            self.child.id()
        };
        self.named = pid;
        self.agent = pid.and_then(|pid| Some((pid, ProcfsHost::start_identity(pid)?)));
        self.agent
            .clone()
            .ok_or_else(|| PoolError::Launch("acp: host has no start identity".into()))
    }

    /// Kills a host that failed to start; a complaint of its launchers in `stderr` replaces `error`, and an agent that
    /// cannot be proven gone replaces both.
    pub(crate) async fn abort(
        mut self,
        error: PoolError,
        stderr: &Path,
        host: Arc<dyn ProcessHost>,
        grace: Duration,
    ) -> PoolError {
        self.kill_all();
        let reaped = self.child.wait().await.is_ok();
        let proof = self.agent.take().map(|(pid, start_identity)| HostProof {
            host,
            pid,
            start_identity,
            grace,
        });
        let gone = match &proof {
            _ if !self.wrapped => true,
            Some(proof) => proof.exited().await,
            None => {
                !self.unanswered
                    && self
                        .named
                        .is_none_or(|pid| ProcfsHost::start_identity(pid).is_none())
            }
        };
        if !(reaped && gone) {
            return PoolError::MayStillRun(proof.map(|proof| proof.stray()));
        }
        // Without a named agent none ever ran, so nothing in the file can be its private words.
        let unplaced = self.placed && self.named.is_none();
        match self.wrapped.then(|| first_line(stderr)).flatten() {
            Some(line) if line.starts_with("bwrap: ") => PoolError::LaunchRefused(format!(
                "acp: the agent could not be kept away from the keyring: {line}"
            )),
            Some(line) if unplaced => PoolError::NeverRan(NotRun::Containment {
                adapter: "acp",
                error: format!("could not start in its project's memory group: {line}"),
            }),
            _ => match error {
                PoolError::Launch(_) => PoolError::NeverRan(NotRun::NotReady("the ACP agent")),
                error => error,
            },
        }
    }

    /// The child is not reaped yet, so its pid still names its own group; an agent that left it is killed by its pid.
    fn kill_all(&mut self) {
        if self.wrapped
            && let Some((pid, start_identity)) = &self.agent
        {
            kill_verified(&ProcfsHost, *pid, start_identity);
        }
        #[cfg(unix)]
        if self.wrapped
            && let Some(group) = self.child.id().and_then(typed_pid)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.start_kill();
    }

    pub(crate) fn is_running(
        &mut self,
        host: &dyn ProcessHost,
        pid: u32,
        start_identity: &str,
    ) -> bool {
        let child = self.child.try_wait();
        match self.wrapped {
            true => host.inspect(pid, start_identity) == Liveness::Alive,
            false => matches!(child, Ok(None)),
        }
    }

    /// Whether the agent, which was already asked to end, is gone; one that outlives `agent.grace` is killed.
    pub(crate) async fn stop(mut self, agent: HostProof) -> bool {
        if !self.wrapped {
            return match tokio::time::timeout(agent.grace, self.child.wait()).await {
                Ok(waited) => waited.is_ok(),
                Err(_) => {
                    let _ = self.child.start_kill();
                    self.child.wait().await.is_ok()
                }
            };
        }
        if !agent.exited().await {
            kill_verified(agent.host.as_ref(), agent.pid, &agent.start_identity);
            if !agent.exited().await {
                return false;
            }
        }
        if tokio::time::timeout(agent.grace, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        true
    }
}

#[cfg(unix)]
fn typed_pid(pid: u32) -> Option<rustix::process::Pid> {
    rustix::process::Pid::from_raw(i32::try_from(pid).ok()?)
}

#[cfg(target_os = "linux")]
fn kill_verified(host: &dyn ProcessHost, pid: u32, start_identity: &str) {
    use rustix::process::{PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

    let Some(pidfd) = typed_pid(pid).and_then(|pid| pidfd_open(pid, PidfdFlags::empty()).ok())
    else {
        return;
    };
    // Checked after opening, so the pidfd cannot name a process that took over the pid.
    if host.inspect(pid, start_identity) == Liveness::Alive {
        let _ = pidfd_send_signal(&pidfd, Signal::KILL);
    }
}

#[cfg(not(target_os = "linux"))]
fn kill_verified(_host: &dyn ProcessHost, _pid: u32, _start_identity: &str) {}

#[cfg(unix)]
async fn wrapped_pid(info: InfoPipe) -> std::io::Result<u32> {
    use tokio::io::AsyncReadExt;

    let mut text = Vec::new();
    tokio::net::unix::pipe::Receiver::from_owned_fd(info)?
        .take(MAX_INFO_BYTES)
        .read_to_end(&mut text)
        .await?;
    serde_json::from_slice::<serde_json::Value>(&text)
        .ok()
        .and_then(|info| u32::try_from(info["child-pid"].as_u64()?).ok())
        .ok_or_else(|| std::io::ErrorKind::InvalidData.into())
}

/// Shown only when a launcher wrote it: anything else there comes from the agent and may be private.
fn first_line(stderr: &Path) -> Option<String> {
    use std::io::Read as _;

    let mut start = Vec::new();
    let file = std::fs::File::open(stderr).ok()?;
    file.take(MAX_INFO_BYTES).read_to_end(&mut start).ok()?;
    let line = String::from_utf8_lossy(&start).lines().next()?.to_owned();
    Some(line.chars().take(MAX_REASON_CHARS).collect())
}
