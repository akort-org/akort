//! Starting a job in its scope, waiting for it, and ending it.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use command_fds::{CommandFdExt, FdMapping};
use rustix::event::{PollFd, PollFlags};
use rustix::process::{WaitId, WaitIdOptions, waitid};

use super::{Host, SLICE, exit_handle, has_exited};
use crate::cgroup::{self, Group};
use crate::folder::QueuedJob;
use crate::job::{JobId, State};

/// `sh` can only name handles of one digit.
const SH_HANDLES: std::ops::RangeInclusive<RawFd> = 3..=9;
const O_CLOEXEC: u32 = 0o2_000_000;
/// systemd-run or the shell overwrites them, the command must see its caller's. On the command line, so never a secret.
const RESTORED: [&str; 3] = ["INVOCATION_ID", "PWD", "OLDPWD"];

#[derive(Debug)]
pub enum Waited {
    /// `over_limit`: the kernel ended it at its own memory limit; `None`: not known.
    Exited {
        status: ExitStatus,
        over_limit: Option<bool>,
    },
    /// systemd-run ended before the command could start; it said why on the command's stderr.
    NotStarted(ExitStatus),
    TimedOut,
    Stopped,
}

/// A job with its start or its command under way. Dropping it is like dying: the next pass ends the scope.
pub struct StartedJob {
    pub(super) job: QueuedJob,
    host: Host,
    pub(super) child: Child,
    exited: OwnedFd,
    start_until: Instant,
    /// To the small `sh` in the scope, until the command may start. Closing it withdraws the start.
    pub(super) line: Option<UnixStream>,
    began: bool,
}

impl QueuedJob {
    /// Runs `program` in the scope, once [`Self::try_start`] gave a place. In `env`, `None` unsets a variable.
    pub fn start(
        self,
        host: &Host,
        program: &OsStr,
        args: &[OsString],
        env: &[(OsString, Option<OsString>)],
    ) -> io::Result<StartedJob> {
        self.expect(State::Started)?;
        let (line, inside) = UnixStream::pair()?;
        let lock = sh_handle(self.held.file.as_fd(), None)?;
        let inside = sh_handle(inside.as_fd(), Some(lock.child_fd))?;
        let mut command = Command::new(&host.systemd_run);
        for (name, value) in env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        let restored = RESTORED.map(|name| original(&command, name));
        command
            .args(scope_args(self.id(), self.record().mem, host.start_limit))
            .arg(&host.sh)
            .arg("-c")
            .arg(script(lock.child_fd, inside.child_fd))
            .arg("sh")
            .args(restored)
            .arg(program)
            .args(args)
            .fd_mappings(vec![lock, inside])
            .map_err(io::Error::other)?;
        let child = command.spawn()?;
        // Our copies of both handles go with it, or neither end would ever see the other close.
        drop(command);
        let exited = exit_handle(&child)?;
        Ok(StartedJob {
            job: self,
            host: host.clone(),
            child,
            exited,
            start_until: Instant::now() + host.start_limit,
            line: Some(line),
            began: false,
        })
    }
}

fn scope_args(id: &JobId, mem: u64, start_limit: Duration) -> Vec<String> {
    let unit = id.scope_name();
    let mut args = [
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--expand-environment=no",
    ]
    .map(str::to_owned)
    .to_vec();
    args.push(format!("--slice={SLICE}"));
    args.push(format!("--unit={unit}"));
    // Its default is the whole command line, secrets included, which the journal keeps.
    args.push(format!("--description={unit}"));
    args.push(format!("--property=MemoryMax={mem}"));
    // Without it a start that systemd puts behind another unit holds its place for as long as that unit takes.
    let start_limit = start_limit.as_millis();
    args.push(format!("--property=JobTimeoutSec={start_limit}ms"));
    args.extend(
        [
            "--property=MemorySwapMax=0",
            "--property=CPUWeight=20",
            "--property=Delegate=yes",
            "--property=OOMPolicy=kill",
            "--",
        ]
        .map(str::to_owned),
    );
    args
}

/// Runs inside the scope: gives the lock back, says that it is there, and becomes the command only after an answer.
fn script(lock: RawFd, line: RawFd) -> String {
    let restore = RESTORED.map(|name| {
        format!("case $1 in =*) export {name}=\"${{1#=}}\" ;; *) unset {name} ;; esac; shift\n")
    });
    let restore = restore.concat();
    format!(
        r#"exec {lock}>&-
echo >&{line} && (read -r go <&{line}) || exit 125
exec {line}>&-
{restore}exec "$@""#
    )
}

/// `=` and the value the command would have without us, `-` for none.
fn original(command: &Command, name: &str) -> OsString {
    let set = command
        .get_envs()
        .find(|(set, _)| *set == name)
        .map(|(_, value)| value.map(OsStr::to_owned));
    let value = set.unwrap_or_else(|| std::env::var_os(name));
    value.map_or_else(
        || "-".into(),
        |value| [OsStr::new("="), &value].into_iter().collect(),
    )
}

/// A copy of `handle` under a number that `sh` can close and that the command does not expect from our caller.
fn sh_handle(handle: BorrowedFd<'_>, taken: Option<RawFd>) -> io::Result<FdMapping> {
    let copy = rustix::io::fcntl_dupfd_cloexec(handle, *SH_HANDLES.start())?;
    let number = copy.as_raw_fd();
    let child_fd = if SH_HANDLES.contains(&number) {
        number
    } else {
        SH_HANDLES
            .rev()
            .find(|number| Some(*number) != taken && closes_on_exec(*number))
            .ok_or_else(|| io::Error::other("handles 3 to 9 are all passed on to the command"))?
    };
    Ok(FdMapping {
        parent_fd: copy,
        child_fd,
    })
}

/// Such a handle is ours alone, so its number is free in the child.
fn closes_on_exec(number: RawFd) -> bool {
    std::fs::read_to_string(format!("/proc/self/fdinfo/{number}"))
        .ok()
        .and_then(|text| {
            let flags = text.lines().find_map(|line| line.strip_prefix("flags:"))?;
            u32::from_str_radix(flags.trim(), 8).ok()
        })
        .is_some_and(|flags| flags & O_CLOEXEC != 0)
}

/// From how often the scope hit its own limit, and how many of its processes the kernel killed for memory.
pub(super) fn over_limit(own_hits: Option<u64>, kills: Option<u64>) -> Option<bool> {
    match (own_hits, kills) {
        (Some(0), _) => Some(false),
        // Known limit: after a hit without a kill, a later kill because the whole computer is full also counts as yes.
        (Some(_), Some(1..)) => Some(true),
        _ => None,
    }
}

impl StartedJob {
    /// Waits for the command, until `until` passes or `stop` becomes readable. Only [`Self::end`] frees the place.
    pub fn wait(
        &mut self,
        until: Option<Instant>,
        stop: Option<BorrowedFd<'_>>,
    ) -> io::Result<Waited> {
        loop {
            // Once the scope is verified, one more look at everything else comes before the go.
            let verified = self.line.is_some() && self.job.held.scope.is_some();
            let now_or_start = if verified {
                Instant::now()
            } else {
                self.start_until
            };
            let own = self.line.as_ref().map(|_| now_or_start);
            let (heard, exited, stopped) = self.poll(until.into_iter().chain(own).min(), stop)?;
            if exited {
                let (status, over_limit) = (self.exit_status()?, self.is_over_limit());
                return Ok(if self.began {
                    Waited::Exited { status, over_limit }
                } else {
                    Waited::NotStarted(status)
                });
            }
            if stopped {
                return Ok(Waited::Stopped);
            }
            if until.is_some_and(|until| until <= Instant::now()) {
                return Ok(Waited::TimedOut);
            }
            if self.line.is_some() && self.start_until <= Instant::now() {
                self.line = None;
                let detail = "systemd did not answer in time, so the start was withdrawn";
                return Err(io::Error::new(io::ErrorKind::TimedOut, detail));
            }
            if verified {
                let line = self.line.take();
                line.map_or(Ok(()), |mut line| line.write_all(b"\n"))?;
                self.began = true;
            } else if heard {
                self.check_scope()?;
            }
        }
    }

    /// Which of these woke us: the start's `sh`, the child's exit, `stop`.
    fn poll(
        &self,
        until: Option<Instant>,
        stop: Option<BorrowedFd<'_>>,
    ) -> io::Result<(bool, bool, bool)> {
        let mut fds = vec![PollFd::new(&self.exited, PollFlags::IN)];
        let [heard, stop] = [
            (self.line.as_ref().map(AsFd::as_fd), PollFlags::IN),
            (stop, PollFlags::IN),
        ]
        .map(|(fd, flags)| {
            fd.map(|fd| {
                fds.push(PollFd::from_borrowed_fd(fd, flags));
                fds.len() - 1
            })
        });
        cgroup::poll_until(&mut fds, until)?;
        let woke =
            |index: Option<usize>| index.is_some_and(|index| !fds[index].revents().is_empty());
        Ok((woke(heard), woke(Some(0)), woke(stop)))
    }

    /// The `sh` says that it is there. Any error withdraws the start.
    pub(super) fn check_scope(&mut self) -> io::Result<()> {
        let Some(mut line) = self.line.take() else {
            return Ok(());
        };
        if line.read(&mut [0])? == 0 {
            return Ok(());
        }
        let scope = self.host.scope(self.job.id())?;
        let scope = scope.ok_or_else(|| io::Error::other("systemd made no scope for the job"))?;
        self.verify(&scope)?;
        self.job.held.scope = Some(scope);
        self.line = Some(line);
        Ok(())
    }

    /// systemd accepts limits that it cannot set, so the kernel's own values count.
    fn verify(&self, scope: &Group) -> io::Result<()> {
        let (mem, page) = (self.job.record().mem, rustix::param::page_size() as u64);
        // The kernel keeps the limit in whole pages.
        let (child, limit) = (self.child.id().to_string(), (mem - mem % page).to_string());
        for (file, wanted) in [
            ("cgroup.procs", child.as_str()),
            ("memory.max", limit.as_str()),
            ("memory.swap.max", "0"),
            ("cpu.weight", "20"),
        ] {
            let found = scope.read(file)?.unwrap_or_default();
            if !found.lines().any(|line| line == wanted) {
                return Err(io::Error::other(format!(
                    "{file} of the job's scope has {:?} instead of {wanted}",
                    found.trim()
                )));
            }
        }
        scope.expect_endable()
    }

    /// Leaves the ended child uncollected; only [`Self::end`] may collect it.
    fn exit_status(&self) -> io::Result<ExitStatus> {
        let child = WaitId::PidFd(self.exited.as_fd());
        let ended = waitid(child, WaitIdOptions::EXITED | WaitIdOptions::NOWAIT)?
            .ok_or_else(|| io::Error::other("the child has not ended"))?;
        let core = if ended.dumped() { 0x80 } else { 0 };
        let raw = match (ended.exit_status(), ended.terminating_signal()) {
            (Some(code), _) => code << 8,
            (None, Some(signal)) => signal | core,
            (None, None) => return Err(io::Error::other("the child ended in an unknown way")),
        };
        Ok(ExitStatus::from_raw(raw))
    }

    /// Whatever cannot be read is not known, and never hides how the command ended.
    fn is_over_limit(&self) -> Option<bool> {
        let scope = self.job.held.scope.as_ref()?;
        let count = |file, key| -> Option<u64> {
            let text = scope.read(file).ok()??;
            cgroup::value(&text, key).ok()
        };
        over_limit(
            count("memory.events.local", "oom"),
            count("memory.events", "oom_kill"),
        )
    }

    /// Ends everything in the scope, then frees the place. `false`: something still runs, so call it again.
    pub fn end(&mut self) -> io::Result<bool> {
        // A start is never killed, since systemd may be moving its process just now: without our answer it ends itself.
        self.line = None;
        // Known limit: systemd may scope the reused number of a systemd-run that was killed or gave up. After our end
        // nobody ends that process; if the launcher was killed in those seconds, the next look may end it.
        if !self.began && !has_exited(&self.exited, self.host.end_limit)? {
            return Ok(false);
        }
        if !self.job.finish(&self.host)? {
            return Ok(false);
        }
        // Our own child, in case the command moved itself to another group.
        self.child.kill()?;
        if has_exited(&self.exited, self.host.end_limit)? {
            // Not before: uncollected it keeps its number, so a slow systemd puts no foreign process into our scope.
            self.child.wait()?;
        }
        Ok(true)
    }
}
