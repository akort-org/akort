//! Runs one pinned, bounded git child at a time.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

use super::parse::fields;
use super::{GitError, RepoGit};
use crate::plan_engine::verify::pinned_git;

pub(super) const LIMITS: Limits = Limits {
    time: Duration::from_secs(60),
    output: 4 * 1024 * 1024,
};
const REAP_LIMIT: Duration = Duration::from_secs(5);
const PINNED: [&str; 9] = [
    "--no-optional-locks",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
];

/// Wall clock of one child and size of each of its output streams.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub time: Duration,
    pub output: usize,
}

pub(super) struct Done {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(super) fn fail(op: &'static str, code: Option<i32>, stderr: impl Into<String>) -> GitError {
    GitError {
        op,
        code,
        stderr: stderr.into(),
    }
}

impl Done {
    pub(super) fn error(&self, op: &'static str) -> GitError {
        let stderr = String::from_utf8_lossy(&self.stderr);
        fail(op, Some(self.code), stderr.trim())
    }

    pub(super) fn success(self, op: &'static str) -> Result<Vec<u8>, GitError> {
        if self.code == 0 {
            Ok(self.stdout)
        } else {
            Err(self.error(op))
        }
    }
}

async fn read_capped(
    pipe: Option<impl AsyncRead + Unpin>,
    cap: usize,
    what: &str,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take(cap as u64 + 1).read_to_end(&mut out).await?;
    }
    if out.len() > cap {
        return Err(io::Error::other(format!("{what} exceeds {cap} bytes")));
    }
    Ok(out)
}

/// Runs one child to its exit; a timeout, an oversized stream or a dropped future kills it.
pub(super) async fn exec(
    mut command: Command,
    op: &'static str,
    input: &[u8],
    limits: Limits,
) -> Result<Done, GitError> {
    let mut child = command
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| fail(op, None, format!("cannot start git: {error}")))?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let feed = async {
        let Some(mut stdin) = stdin else {
            return Ok(());
        };
        match stdin.write_all(input).await {
            // A child that stopped reading reports why through its exit code.
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(error),
            _ => Ok(()),
        }
    };
    let finished = tokio::time::timeout(limits.time, async {
        let ((), stdout, stderr) = tokio::try_join!(
            feed,
            read_capped(stdout, limits.output, "stdout"),
            read_capped(stderr, limits.output, "stderr"),
        )?;
        io::Result::Ok((child.wait().await?, stdout, stderr))
    })
    .await;
    let reason = match finished {
        Ok(Ok((status, stdout, stderr))) => {
            return match status.code() {
                Some(code) => Ok(Done {
                    code,
                    stdout,
                    stderr,
                }),
                None => Err(fail(op, None, format!("git was killed: {status}"))),
            };
        }
        Ok(Err(error)) => error.to_string(),
        Err(_) => format!("git did not finish within {:?}", limits.time),
    };
    if !matches!(
        tokio::time::timeout(REAP_LIMIT, child.kill()).await,
        Ok(Ok(()))
    ) {
        tracing::warn!(op, "a killed git process was not reaped in time");
    }
    Err(fail(op, None, reason))
}

impl RepoGit {
    pub(super) fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = pinned_git(dir, self.home.path());
        command.args(PINNED).args(args);
        Command::from(command)
    }

    /// Runs in the bound repository.
    pub(super) async fn run(&self, op: &'static str, args: &[&str]) -> Result<Done, GitError> {
        exec(self.command(&self.repo_root, args), op, &[], LIMITS).await
    }

    /// Like `command`, but a lane worktree without its `.git` is never read as part of an enclosing repository.
    pub(super) fn command_in(&self, worktree: &Path, args: &[&str]) -> Command {
        let mut command = self.command(worktree, args);
        if worktree != self.repo_root
            && let Some(parent) = worktree.parent()
        {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        command
    }

    pub(super) async fn run_in(
        &self,
        worktree: &Path,
        op: &'static str,
        args: &[&str],
    ) -> Result<Done, GitError> {
        exec(self.command_in(worktree, args), op, &[], LIMITS).await
    }

    /// Switches every hook declared as `hook.<name>.command` off for `command`; `core.hooksPath` does not cover them.
    pub(super) async fn without_hooks(
        &self,
        dir: &Path,
        mut command: Command,
    ) -> Result<Command, GitError> {
        const LIST: &str = "config --get-regexp";
        let args = [
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^hook\..*\.event$",
        ];
        let listed = self.run_in(dir, LIST, &args).await?;
        if !matches!(listed.code, 0 | 1) {
            return Err(listed.error(LIST));
        }
        let hooks: BTreeSet<String> = fields(LIST, &listed.stdout)?
            .iter()
            .filter_map(|key| key.strip_suffix(".event"))
            .map(str::to_owned)
            .collect();
        command.env("GIT_CONFIG_COUNT", hooks.len().to_string());
        for (index, hook) in hooks.iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{index}"), format!("{hook}.enabled"))
                .env(format!("GIT_CONFIG_VALUE_{index}"), "false");
        }
        Ok(command)
    }

    pub(super) async fn run_hookless(
        &self,
        dir: &Path,
        command: Command,
        op: &'static str,
        input: &[u8],
    ) -> Result<Done, GitError> {
        self.run_hookless_within(dir, command, op, input, LIMITS)
            .await
    }

    pub(super) async fn run_hookless_within(
        &self,
        dir: &Path,
        command: Command,
        op: &'static str,
        input: &[u8],
        limits: Limits,
    ) -> Result<Done, GitError> {
        let command = self.without_hooks(dir, command).await?;
        exec(command, op, input, limits).await
    }
}
