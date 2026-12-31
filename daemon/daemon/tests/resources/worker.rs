//! A program that takes memory when it is told to. It ends when its stdin closes, so none outlives its test.

use std::process::Stdio;
use std::time::Duration;

use akort_daemon_containment::resources::LaunchPrefix;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

use super::rig::{LIMIT, gone};

pub const PYTHON: &str = "/usr/bin/python3";

/// `grow <MiB>` takes memory a MiB at a time; `leave` starts a process in a session of its own that would stay.
pub const PROGRAM: &str = r#"
import subprocess, sys, time
held = []
print("ready", flush=True)
for line in sys.stdin:
    word, *rest = line.split()
    if word == "grow":
        for _ in range(int(rest[0])):
            held.append(bytearray(b"\1") * (1 << 20))
            time.sleep(0.001)
        print(len(held), flush=True)
    else:
        quiet = subprocess.DEVNULL
        left = subprocess.Popen(["/usr/bin/sleep", "300"], start_new_session=True, stdin=quiet, stdout=quiet, stderr=quiet)
        print(left.pid, flush=True)
"#;

pub struct Worker {
    child: Child,
    pid: u32,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Worker {
    /// Behind the prefix of a permit, as a caller with a command of its own starts it.
    pub async fn behind(prefix: &LaunchPrefix) -> Self {
        let child = Command::new(&prefix.argv[0])
            .args(&prefix.argv[1..])
            .args([PYTHON, "-c", PROGRAM])
            .env_clear()
            .envs(prefix.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .expect("start a worker");
        Self::over(child).await
    }

    /// Over a program started elsewhere with both pipes, once it runs.
    pub async fn over(mut child: Child) -> Self {
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut worker = Self {
            pid: child.id().expect("a running worker"),
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
        };
        assert_eq!(worker.line().await.as_deref(), Some("ready"));
        worker
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// `None`: it is dead.
    async fn line(&mut self) -> Option<String> {
        let line = timeout(LIMIT, self.lines.next_line()).await;
        line.expect("an answer in time").ok().flatten()
    }

    async fn ask(&mut self, order: &str) -> Option<String> {
        // A dead worker's pipe is broken; the missing answer says so as well.
        let _ = self.stdin.write_all(order.as_bytes()).await;
        self.line().await
    }

    /// What it holds afterwards, in MiB. `None`: it was killed on the way.
    pub async fn grow(&mut self, mib: u64) -> Option<u64> {
        let held = self.ask(&format!("grow {mib}\n")).await?;
        Some(held.parse().expect("a number"))
    }

    /// The pid of a process that stays when this one ends.
    pub async fn leave_behind(&mut self) -> u32 {
        let pid = self.ask("leave\n").await.expect("a live worker");
        pid.parse().expect("a pid")
    }

    pub async fn end(self) {
        let Self {
            mut child,
            stdin,
            lines,
            ..
        } = self;
        drop((stdin, lines));
        if timeout(Duration::from_secs(10), child.wait())
            .await
            .is_err()
        {
            child.kill().await.expect("kill a worker");
        }
    }

    /// Ended by someone else.
    pub async fn ended(mut self) {
        let status = timeout(LIMIT, self.child.wait()).await;
        let status = status.expect("ended in time").expect("exit status");
        assert!(!status.success(), "{status}");
        assert!(gone(self.pid));
    }
}
