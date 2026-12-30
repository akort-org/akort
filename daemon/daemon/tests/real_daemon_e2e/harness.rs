// SPDX-License-Identifier: AGPL-3.0-only
//! Temp dirs and the akortd child process.

use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const LIMIT: Duration = Duration::from_secs(60);
pub const POLL: Duration = Duration::from_millis(10);

/// A state dir and a fake HOME under a path short enough for Unix sockets.
pub struct Sandbox(PathBuf);

/// The shim socket of a CLI session is the longest path akortd derives here; it is refused only once a turn starts.
fn sockets_fit(sandbox: &Path) -> Result<PathBuf, akort_shim::ShimError> {
    akort_shim::socket_path(&sandbox.join("state"), &akort_shim::ShimId::new())
}

impl Sandbox {
    pub fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let name = format!("akd-{}", &id[id.len() - 10..]);
        let temp = fs::canonicalize(std::env::temp_dir()).expect("temp dir");
        let mut path = temp.join(&name);
        if let Err(error) = sockets_fit(&path) {
            eprintln!("real_daemon_e2e: using /tmp instead of {temp:?}: {error}");
            path = fs::canonicalize("/tmp").expect("/tmp").join(&name);
        }
        sockets_fit(&path).expect("a sandbox path short enough for every socket");
        fs::create_dir(&path).expect("sandbox");
        fs::create_dir(path.join("home")).expect("home");
        Self(path)
    }

    pub fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    pub fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct Akortd {
    child: Child,
    log: PathBuf,
    pub environment_id: String,
}

impl Akortd {
    pub fn start(sandbox: &Sandbox, extra: &[String]) -> Self {
        let home = sandbox.home();
        let log = sandbox.path().join("akortd.log");
        let stderr = File::options()
            .create(true)
            .append(true)
            .open(&log)
            .expect("log");
        let mut child = Command::new(env!("CARGO_BIN_EXE_akortd"))
            .env_clear()
            .env("RUST_LOG", "info")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("PATH", "/usr/bin:/bin")
            .arg("--state-dir")
            .arg(sandbox.state())
            .args(["--update-check-interval-secs", "0"])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("spawn akortd");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        let mut copy = File::options().append(true).open(&log).expect("log");
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = writeln!(copy, "{line}");
                if let Some(rest) = line.strip_prefix("akortd ready environment=") {
                    let env = rest.split_whitespace().next().unwrap_or_default();
                    let _ = tx.send(env.to_owned());
                }
            }
        });
        let mut daemon = Self {
            child,
            log,
            environment_id: String::new(),
        };
        daemon.environment_id = rx.recv_timeout(LIMIT).expect("akortd never became ready");
        daemon
    }

    pub fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// SIGTERM and wait for a clean exit.
    pub fn terminate(mut self) {
        let pid = rustix::process::Pid::from_raw(self.child.id() as i32).expect("pid");
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("SIGTERM");
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll akortd") {
                assert!(status.success(), "unclean exit: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "akortd ignored SIGTERM");
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for Akortd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let log = self.log_text();
            let lines: Vec<&str> = log.lines().collect();
            let tail = lines[lines.len().saturating_sub(120)..].join("\n");
            eprintln!("---- akortd log (tail) ----\n{tail}\n---- end of akortd log ----");
        }
    }
}

/// Polls `probe` until it yields a value; panics with `what` after [`LIMIT`].
pub async fn until<T, F>(what: &str, mut probe: F) -> T
where
    F: AsyncFnMut() -> Option<T>,
{
    let found = tokio::time::timeout(LIMIT, async {
        loop {
            if let Some(value) = probe().await {
                return value;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}
