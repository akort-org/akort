//! Runs one command of an attempt: directly, or in its project's slice behind a gate only a live claim opens.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::resources::{Launch, LaunchPrefix, PermitError, Resources};
use akort_daemon_runtime::mesh::DaemonCore;
use akort_proto::v1;
use rusqlite::params;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::timeout;

use super::worker::{MEMORY_LIMIT_UNAVAILABLE, PROJECT_UNKNOWN};
use super::{VerifyCommand, intent_key};

/// Runs behind the permit's prefix. All before `ready` is the launcher's failure, all after `go` the command's result.
const GATE: &str = r#"echo ready; read -r go || exit 95; [ "$go" = go ] || exit 95; exec "$@" </dev/null >/dev/null 2>&1"#;
const READY: &[u8] = b"ready\n";
const GO: &[u8] = b"go\n";
/// From the spawn until the launcher waits at the gate.
const LAUNCH_LIMIT: Duration = Duration::from_secs(30);
const REAP_LIMIT: Duration = Duration::from_secs(10);
/// Above the 10 s each scope gets, so that this only ends a call that hangs.
const END_LIMIT: Duration = Duration::from_secs(30);
const MAX_LAUNCH_ERROR_BYTES: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Ran {
    Passed,
    Failed,
    /// Nothing ran and a retry cannot change that: the attempt settles as failed with this reason.
    Refused(String),
}

/// Where and with what a command runs.
#[derive(Debug, Clone, Copy)]
pub(super) struct CommandLine<'a> {
    pub(super) command: &'a VerifyCommand,
    pub(super) dir: &'a Path,
    pub(super) target_dir: &'a Path,
}

impl CommandLine<'_> {
    /// `None`: the command names no program.
    pub(super) fn process(
        &self,
        launcher: Option<(&LaunchPrefix, &Path)>,
    ) -> Option<std::process::Command> {
        let (program, args) = self.command.argv.split_first()?;
        let mut process = match launcher {
            None => {
                let mut process = std::process::Command::new(program);
                process.args(args);
                process
            }
            Some((prefix, sh)) => {
                let (launcher, rest) = prefix.argv.split_first()?;
                let mut process = std::process::Command::new(launcher);
                process.args(rest).arg(sh).args(["-c", GATE, "sh"]);
                process.arg(program).args(args);
                process
            }
        };
        process
            .current_dir(self.dir)
            .envs(self.command.env.iter().map(|(key, value)| (key, value)))
            .env("CARGO_TARGET_DIR", self.target_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some((prefix, _)) = launcher {
            process
                .envs(prefix.env.iter().map(|(key, value)| (key, value)))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        Some(process)
    }
}

pub(super) trait CommandRunner {
    /// `Err`: the command proved nothing, and something it started may still write to the snapshot.
    fn run(&self, index: u32, line: CommandLine<'_>) -> io::Result<Ran>;
}

/// Runs beside the caller, in its own memory group; for callers without [`Resources`].
pub(super) struct Direct;

impl CommandRunner for Direct {
    fn run(&self, _index: u32, line: CommandLine<'_>) -> io::Result<Ran> {
        let passed = line
            .process(None)
            .and_then(|mut process| process.status().ok())
            .is_some_and(|status| status.success());
        Ok(if passed { Ran::Passed } else { Ran::Failed })
    }
}

/// Runs each command under a permit of its own and returns only once nothing of it is left. Blocks its thread.
pub(super) struct Placed {
    pub(super) runtime: Handle,
    pub(super) core: Arc<DaemonCore>,
    pub(super) resources: Arc<Resources>,
    pub(super) project_id: String,
    pub(super) attempt_id: String,
    pub(super) generation: u64,
}

impl CommandRunner for Placed {
    fn run(&self, index: u32, line: CommandLine<'_>) -> io::Result<Ran> {
        self.runtime.block_on(self.place(index, line))
    }
}

impl Placed {
    /// Every wait in here ends at a shutdown or at a time limit, because akortd joins this thread when it stops.
    async fn place(&self, index: u32, line: CommandLine<'_>) -> io::Result<Ran> {
        if line.command.argv.is_empty() {
            return Ok(Ran::Failed);
        }
        let mut stop = self.core.shutdown_receiver();
        let asked = tokio::select! {
            biased;
            () = stopping(&mut stop) => return Err(stopped()),
            asked = self.resources.permit(Launch::Verify {
                project_id: self.project_id.clone(),
                attempt_id: self.attempt_id.clone(),
                generation: self.generation,
                index,
            }) => asked,
        };
        let permit = match asked {
            Ok(permit) => permit,
            Err(PermitError::ProjectUnknown) => {
                return Ok(Ran::Refused(PROJECT_UNKNOWN.to_owned()));
            }
            Err(PermitError::Refused(reason)) if self.limit_cannot_apply() => {
                tracing::warn!(
                    code = "verify_memory_limit_unavailable",
                    attempt_id = %self.attempt_id,
                    %reason,
                    "a verify command may not run without its project's memory limit"
                );
                return Ok(Ran::Refused(format!("{MEMORY_LIMIT_UNAVAILABLE}:{reason}")));
            }
            Err(PermitError::Refused(reason)) => {
                return Err(io::Error::other(format!(
                    "verify command {index} got no launch permit: {reason}"
                )));
            }
        };
        let prefix = permit.prefix().cloned();
        let spawned = self.spawn(prefix.as_ref(), line);
        let mut child = match spawned {
            Ok(child) => child,
            Err(_) if prefix.is_none() => return Ok(Ran::Failed),
            Err(error) => {
                return Err(io::Error::other(format!(
                    "the launcher of verify command {index} did not start: {error}"
                )));
            }
        };
        permit.started();
        let ran = tokio::select! {
            biased;
            () = stopping(&mut stop) => Err(stopped()),
            ran = self.attend(&mut child, prefix.is_some()) => ran,
        };
        // Reaped first: afterwards no scope of this launcher can still appear.
        reap(&mut child).await?;
        let ended = timeout(END_LIMIT, self.resources.end_attempt(&self.attempt_id)).await;
        let left = match ended {
            Ok(Ok(_)) => return ran,
            Ok(Err(reason)) => reason,
            Err(_) => format!("no answer within {} s", END_LIMIT.as_secs()),
        };
        Err(io::Error::other(match ran {
            Ok(_) => format!("what verify command {index} started may still run: {left}"),
            Err(error) => format!("{error}; what it started may still run: {left}"),
        }))
    }

    /// The one refusal that no retry changes: a stored limit on a computer that cannot apply any.
    fn limit_cannot_apply(&self) -> bool {
        self.resources.capability().is_err()
            && self.core.read(|state| {
                state
                    .get::<v1::Project>(&self.project_id)
                    .and_then(|project| project.settings.as_ref())
                    .is_some_and(|settings| settings.memory_max_mib > 0)
            })
    }

    fn spawn(&self, prefix: Option<&LaunchPrefix>, line: CommandLine<'_>) -> io::Result<Child> {
        let launcher = match prefix {
            None => None,
            Some(prefix) => {
                let support = self
                    .resources
                    .support()
                    .map_err(|unavailable| io::Error::other(unavailable.to_string()))?;
                Some((prefix, support.tools.sh.as_path()))
            }
        };
        let process = line
            .process(launcher)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no program to run"))?;
        tokio::process::Command::from(process)
            .kill_on_drop(true)
            .spawn()
    }

    async fn attend(&self, child: &mut Child, gated: bool) -> io::Result<Ran> {
        if gated {
            self.open_gate(child).await?;
        }
        let status = child.wait().await?;
        Ok(if status.success() {
            Ran::Passed
        } else {
            Ran::Failed
        })
    }

    /// Lets the command run if the claim still holds. Returning early drops the pipe, and the launcher exits.
    async fn open_gate(&self, child: &mut Child) -> io::Result<()> {
        let mut gate = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("the launcher has no gate"))?;
        timeout(LAUNCH_LIMIT, at_gate(child)).await.map_err(|_| {
            io::Error::other(format!(
                "the launcher did not reach the gate within {} s",
                LAUNCH_LIMIT.as_secs()
            ))
        })??;
        if !self.claim_holds().await? {
            return Err(io::Error::other(format!(
                "the claim moved on from generation {}; the command did not run",
                self.generation
            )));
        }
        gate.write_all(GO).await?;
        gate.flush().await
    }

    async fn claim_holds(&self) -> io::Result<bool> {
        let (key, generation) = (intent_key(&self.attempt_id), self.generation as i64);
        self.core
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT EXISTS (SELECT 1 FROM outbox WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2)",
                    params![key, generation],
                    |row| row.get(0),
                )?)
            })
            .await
            .map_err(io::Error::other)
    }
}

/// Waits for the launcher's `ready`; `Err` carries what it wrote instead.
async fn at_gate(child: &mut Child) -> io::Result<()> {
    let (Some(mut report), Some(errors)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(io::Error::other("the launcher has no report pipe"));
    };
    let mut said = [0u8; READY.len()];
    if report.read_exact(&mut said).await.is_ok() && said == READY {
        return Ok(());
    }
    drop(report);
    let mut detail = Vec::new();
    errors
        .take(MAX_LAUNCH_ERROR_BYTES)
        .read_to_end(&mut detail)
        .await?;
    let status = child.wait().await?;
    Err(io::Error::other(format!(
        "the launcher failed before the command could run ({status}): {}",
        String::from_utf8_lossy(&detail).trim()
    )))
}

/// Kills the launcher or command if it still runs, and collects it.
async fn reap(child: &mut Child) -> io::Result<()> {
    if child.id().is_none() {
        return Ok(());
    }
    timeout(REAP_LIMIT, child.kill()).await.map_err(|_| {
        io::Error::other(format!(
            "a verify command was still there {} s after it was killed",
            REAP_LIMIT.as_secs()
        ))
    })?
}

async fn stopping(stop: &mut watch::Receiver<bool>) {
    // An error means the daemon is gone, which is a stop as well.
    let _ = stop.wait_for(|stopped| *stopped).await;
}

fn stopped() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "akortd is stopping; the verify command is run again after the next start",
    )
}
