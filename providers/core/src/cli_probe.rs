//! Asks a provider's own CLI one question in a throwaway home, so no login, setting or keyring of the user is reached.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use akort_daemon_kernel::provider_catalog::DiscoveredModel;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::cli_login::CliLogin;
use crate::provider::{BrowserLogin, ModelListing};

/// How long a CLI may take to answer.
pub const DEADLINE: Duration = Duration::from_secs(10);

const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;
const KILL_GRACE: Duration = Duration::from_secs(2);
const REMOVE_ATTEMPTS: u32 = 25;
const REMOVE_PAUSE: Duration = Duration::from_millis(20);

const LOCALE_ENV: [&str; 4] = ["LANG", "LC_ALL", "TERM", "TZ"];
/// Without these Windows starts no script and opens no socket.
const SYSTEM_ENV: &[&str] = match cfg!(windows) {
    true => &["SYSTEMROOT", "PATHEXT", "COMSPEC"],
    false => &[],
};
const PROVIDER_DIR: &str = "provider";
const HOME_DIRS: [(&str, &str); 10] = [
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_CACHE_HOME", "cache"),
    ("XDG_RUNTIME_DIR", "run"),
    ("TMPDIR", "tmp"),
    ("TEMP", "tmp"),
    ("TMP", "tmp"),
    ("APPDATA", "config"),
    ("LOCALAPPDATA", "data"),
];

/// Why a CLI gave no answer; never quotes what it printed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeError {
    #[error("{0}")]
    Unavailable(String),
    #[error("no private folder could be made for the command: {0}")]
    Home(std::io::ErrorKind),
    #[error("the command could not be started: {0}")]
    Spawn(std::io::ErrorKind),
    #[error("the command ended without an answer")]
    Ended,
    #[error("the command did not answer within {0:?}")]
    TimedOut(Duration),
    #[error("the command printed too much without an answer")]
    TooLong,
    #[error("{0}")]
    Refused(&'static str),
    #[error("the question was abandoned")]
    Abandoned,
}

/// What one line of output means to the caller.
pub enum Step<T> {
    Skip,
    /// More request lines, without their line ends.
    Send(Vec<String>),
    Done(T),
    Refused(&'static str),
}

pub struct CliProbe {
    /// Only its binary and search path are used.
    pub cli: CliLogin,
    pub args: &'static [&'static str],
    /// The variable that names the provider's own home.
    pub home_env: &'static str,
    pub deadline: Duration,
}

impl CliProbe {
    /// Sends `opening`, then feeds each output line to `step`. The CLI's process group and home are gone when this returns, and soon after it is dropped.
    pub async fn run<T: Send + 'static>(
        self,
        opening: Vec<String>,
        step: impl FnMut(&[u8]) -> Step<T> + Send + 'static,
    ) -> Result<T, ProbeError> {
        // The task outlives a dropped caller, whose end of the channel closes, and still cleans up.
        let (_caller, abandoned) = oneshot::channel::<()>();
        tokio::spawn(self.run_to_cleanup(opening, step, abandoned))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "cli_probe_task_failed");
                Err(ProbeError::Abandoned)
            })
    }

    async fn run_to_cleanup<T>(
        self,
        opening: Vec<String>,
        step: impl FnMut(&[u8]) -> Step<T>,
        abandoned: oneshot::Receiver<()>,
    ) -> Result<T, ProbeError> {
        let home = ProbeHome::create().map_err(|error| ProbeError::Home(error.kind()))?;
        let child = self.command(&home.0)?.spawn();
        let mut group = ProbeGroup(child.map_err(|error| ProbeError::Spawn(error.kind()))?);
        let answer = tokio::select! {
            answer = tokio::time::timeout(self.deadline, talk(&mut group.0, opening, step)) => {
                answer.unwrap_or(Err(ProbeError::TimedOut(self.deadline)))
            }
            _ = abandoned => Err(ProbeError::Abandoned),
        };
        group.stop().await;
        home.remove().await;
        answer
    }

    fn command(&self, home: &Path) -> Result<Command, ProbeError> {
        let binary = self
            .cli
            .command(home)
            .map_err(|error| ProbeError::Unavailable(error.to_string()))?
            .binary;
        let inherited = LOCALE_ENV
            .iter()
            .chain(SYSTEM_ENV)
            .filter_map(|key| Some((*key, std::env::var_os(key)?)));
        let mut command = Command::new(binary);
        command
            .args(self.args)
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env_clear()
            .envs(inherited)
            .envs(self.cli.search_path.iter().map(|path| ("PATH", path)))
            .envs(HOME_DIRS.map(|(key, dir)| (key, home.join(dir))))
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env(self.home_env, home.join(PROVIDER_DIR));
        #[cfg(unix)]
        command.process_group(0);
        Ok(command)
    }
}

async fn talk<T>(
    child: &mut Child,
    opening: Vec<String>,
    mut step: impl FnMut(&[u8]) -> Step<T>,
) -> Result<T, ProbeError> {
    let pipes = child.stdin.take().zip(child.stdout.take());
    let (mut to, from) = pipes.ok_or(ProbeError::Ended)?;
    let mut from = BufReader::new(from.take(MAX_OUTPUT_BYTES));
    let mut requests = opening;
    let mut line = Vec::new();
    loop {
        for mut request in requests.drain(..) {
            request.push('\n');
            to.write_all(request.as_bytes())
                .await
                .map_err(|_| ProbeError::Ended)?;
        }
        to.flush().await.map_err(|_| ProbeError::Ended)?;
        line.clear();
        let read = from.read_until(b'\n', &mut line).await;
        if from.get_ref().limit() == 0 && !line.ends_with(b"\n") {
            return Err(ProbeError::TooLong);
        }
        if read.map_err(|_| ProbeError::Ended)? == 0 {
            return Err(ProbeError::Ended);
        }
        match step(&line) {
            Step::Skip => {}
            Step::Send(more) => requests = more,
            Step::Done(value) => return Ok(value),
            Step::Refused(reason) => return Err(ProbeError::Refused(reason)),
        }
    }
}

/// A CLI that leads its own process group; `Child::id` is `None` once it is reaped, so a recycled pid is never signalled.
struct ProbeGroup(Child);

impl ProbeGroup {
    fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self
            .0
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.0.start_kill();
    }

    async fn stop(mut self) {
        #[cfg(windows)]
        self.kill_tree().await;
        self.kill();
        if !matches!(
            tokio::time::timeout(KILL_GRACE, self.0.wait()).await,
            Ok(Ok(_))
        ) {
            tracing::warn!(pid = self.0.id(), "cli_probe_not_reaped");
        }
    }

    /// Windows has no process group to kill, and an npm launcher runs the real CLI as its child.
    #[cfg(windows)]
    async fn kill_tree(&self) {
        let Some((pid, root)) = self.0.id().zip(std::env::var_os("SYSTEMROOT")) else {
            tracing::warn!("cli_probe_tree_not_killed");
            return;
        };
        let killed = Command::new(PathBuf::from(root).join("System32").join("taskkill.exe"))
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        if !matches!(
            tokio::time::timeout(KILL_GRACE, killed).await,
            Ok(Ok(status)) if status.success()
        ) {
            tracing::warn!(pid, "cli_probe_tree_not_killed");
        }
    }
}

impl Drop for ProbeGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

struct ProbeHome(PathBuf);

impl ProbeHome {
    fn create() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("akort-cli-probe-{}", uuid::Uuid::now_v7()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // Not recursive: a folder someone else put there is refused.
        builder.create(&path)?;
        let home = Self(path);
        builder.recursive(true);
        for dir in HOME_DIRS.iter().map(|(_, dir)| *dir).chain([PROVIDER_DIR]) {
            builder.create(home.0.join(dir))?;
        }
        Ok(home)
    }

    /// A killed descendant may still be finishing a write, so removal is tried again; `Drop` tries last and warns.
    async fn remove(self) {
        for _ in 0..REMOVE_ATTEMPTS {
            if tokio::fs::remove_dir_all(&self.0).await.is_ok() {
                return;
            }
            tokio::time::sleep(REMOVE_PAUSE).await;
        }
    }
}

impl Drop for ProbeHome {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.0) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(home = %self.0.display(), %error, "cli_probe_home_left_behind");
            }
            _ => {}
        }
    }
}

/// The `(model_key, label)` rows a CLI listed, or all of `table` marked degraded. The table's label wins, and a row without a label shows its key.
pub fn live_or_table(
    table: &[(&str, &str)],
    found: Result<Vec<(String, String)>, ProbeError>,
) -> ModelListing {
    let mut models: Vec<DiscoveredModel> = Vec::new();
    let problem = match found {
        Ok(rows) => {
            for (key, label) in rows {
                let (key, label) = (key.trim(), label.trim());
                if key.is_empty() || models.iter().any(|model| model.model_key == key) {
                    continue;
                }
                let known = table.iter().find(|(listed, _)| *listed == key);
                let label = match known {
                    Some((_, label)) => label,
                    None if label.is_empty() => key,
                    None => label,
                };
                models.push(DiscoveredModel {
                    model_key: key.to_owned(),
                    label: label.to_owned(),
                });
            }
            "the command listed no models".to_owned()
        }
        Err(error) => error.to_string(),
    };
    if !models.is_empty() {
        return ModelListing {
            models,
            degraded: Vec::new(),
        };
    }
    ModelListing {
        degraded: vec![format!("built-in model list used: {problem}")],
        ..ModelListing::from_table(table)
    }
}

#[cfg(all(test, unix))]
#[path = "cli_probe_tests.rs"]
mod tests;
