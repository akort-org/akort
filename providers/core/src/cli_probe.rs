//! Asks a provider's own CLI one question in a throwaway home, so no login, setting or keyring of the user is reached.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use akort_daemon_kernel::provider_catalog::DiscoveredModel;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::cli_login::CliLogin;
use crate::probe::usable_model_text;
use crate::provider::{BrowserLogin, ModelListing};

/// How long a CLI may take to answer.
pub const DEADLINE: Duration = Duration::from_secs(10);

const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;
const KILL_GRACE: Duration = Duration::from_secs(2);
/// Longer than killing and removing may take together.
const CLEANUP_LIMIT: Duration = Duration::from_secs(6);
const EXIT_POLL: Duration = Duration::from_millis(50);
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
    /// Sends `opening`, then feeds each output line to `step`. The CLI's process group and home are gone when this returns or is dropped.
    pub async fn run<T: Send + 'static>(
        self,
        opening: Vec<String>,
        step: impl FnMut(&[u8]) -> Step<T> + Send + 'static,
    ) -> Result<T, ProbeError> {
        let (tell, answer) = oneshot::channel();
        let (abandon, abandoned) = oneshot::channel();
        let (finish, finished) = mpsc::channel();
        // A thread of its own: cleaning up blocks, and must go on when the caller's runtime stops.
        let started = std::thread::Builder::new()
            .name("cli-probe".into())
            .spawn(move || {
                let _finish = finish;
                let _ = tell.send(self.run_to_cleanup(opening, step, abandoned));
            });
        started.map_err(|error| ProbeError::Spawn(error.kind()))?;
        let _asking = Asking {
            abandon: Some(abandon),
            finished,
        };
        answer.await.unwrap_or_else(|_| {
            tracing::warn!("cli_probe_thread_failed");
            Err(ProbeError::Abandoned)
        })
    }

    /// Blocking.
    fn run_to_cleanup<T>(
        self,
        opening: Vec<String>,
        step: impl FnMut(&[u8]) -> Step<T>,
        abandoned: oneshot::Receiver<()>,
    ) -> Result<T, ProbeError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| ProbeError::Spawn(error.kind()))?;
        // Declared before the child, so it is removed after the child is killed.
        let home = ProbeHome::create().map_err(|error| ProbeError::Home(error.kind()))?;
        let mut command = self.command(&home.0)?;
        runtime.block_on(async {
            let child = command.spawn();
            let mut group = ProbeGroup(child.map_err(|error| ProbeError::Spawn(error.kind()))?);
            let answer = tokio::select! {
                answer = tokio::time::timeout(self.deadline, talk(&mut group.0, opening, step)) => {
                    answer.unwrap_or(Err(ProbeError::TimedOut(self.deadline)))
                }
                _ = abandoned => Err(ProbeError::Abandoned),
            };
            group.stop().await;
            answer
        })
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

/// Dropping it ends the question and waits, for a bounded time, until its thread has cleaned up.
struct Asking {
    abandon: Option<oneshot::Sender<()>>,
    /// Never carries a value; it closes when the thread ends.
    finished: mpsc::Receiver<()>,
}

impl Drop for Asking {
    fn drop(&mut self) {
        drop(self.abandon.take());
        if self.finished.recv_timeout(CLEANUP_LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            tracing::warn!("cli_probe_cleanup_unfinished");
        }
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
        if let Some(group) = typed_pid(&self.0)
            && let Err(error) =
                rustix::process::kill_process_group(group, rustix::process::Signal::KILL)
        {
            let leader_ended = matches!(self.0.try_wait(), Ok(Some(_)));
            if group_may_survive(error, leader_ended, cfg!(target_os = "macos")) {
                tracing::warn!(group = group.as_raw_nonzero().get(), %error, "cli_probe_group_not_killed");
            }
        }
        if let Some(pid) = self.0.id()
            && let Err(error) = self.0.start_kill()
        {
            tracing::warn!(pid, %error, "cli_probe_not_killed");
        }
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

#[cfg(unix)]
fn typed_pid(child: &Child) -> Option<rustix::process::Pid> {
    rustix::process::Pid::from_raw(i32::try_from(child.id()?).ok()?)
}

/// macOS answers `EPERM` for a group whose only member is an ended, unreaped leader.
#[cfg(unix)]
fn group_may_survive(error: rustix::io::Errno, leader_ended: bool, macos: bool) -> bool {
    use rustix::io::Errno;
    error != Errno::SRCH && !(error == Errno::PERM && leader_ended && macos)
}

/// Resolves once `child` has ended. On Unix it stays unreaped, so its pid still names its own process group.
pub async fn ended(child: &mut Child) {
    while !has_ended(child) {
        tokio::time::sleep(EXIT_POLL).await;
    }
}

#[cfg(unix)]
fn has_ended(child: &mut Child) -> bool {
    use rustix::io::Errno;
    use rustix::process::{WaitId, WaitIdOptions, waitid};

    let Some(pid) = typed_pid(child) else {
        return true;
    };
    let look = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    !matches!(waitid(WaitId::Pid(pid), look), Ok(None) | Err(Errno::INTR))
}

#[cfg(not(unix))]
fn has_ended(child: &mut Child) -> bool {
    !matches!(child.try_wait(), Ok(None))
}

/// Blocking to make and to drop.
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
}

impl Drop for ProbeHome {
    fn drop(&mut self) {
        // A killed descendant may still be finishing a write, so removal is tried again.
        for _ in 0..REMOVE_ATTEMPTS {
            if std::fs::remove_dir_all(&self.0).is_ok() {
                return;
            }
            std::thread::sleep(REMOVE_PAUSE);
        }
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(home = %self.0.display(), %error, "cli_probe_home_left_behind");
        }
    }
}

/// One warning per listing for the models that show their id because the provider gave them no usable label.
pub fn warn_unlabelled(provider: &str, model_keys: &[String]) {
    if let Some(first) = model_keys.first() {
        let count = model_keys.len();
        tracing::warn!(
            provider,
            count,
            first,
            "model_labels_missing: the model id is shown"
        );
    }
}

/// The rows a CLI listed, or all of `table`, which advertises no efforts, marked degraded. The table's label wins, and a row without a label shows its key.
pub fn live_or_table(
    provider: &str,
    table: &[(&str, &str)],
    found: Result<Vec<DiscoveredModel>, ProbeError>,
) -> ModelListing {
    let from_table = |problem: String| ModelListing {
        degraded: vec![format!("built-in model list used: {problem}")],
        ..ModelListing::from_table(table)
    };
    let rows = match found {
        Ok(rows) => rows,
        Err(error) => return from_table(error.to_string()),
    };
    let mut models: Vec<DiscoveredModel> = Vec::new();
    let (mut unlabelled, mut unusable) = (Vec::new(), 0_usize);
    for row in rows {
        let (key, label) = (row.model_key.trim(), row.label.trim());
        if !usable_model_text(key) {
            unusable += 1;
            continue;
        }
        if models.iter().any(|model| model.model_key == key) {
            continue;
        }
        let known = table.iter().find(|(listed, _)| *listed == key);
        let label = match known {
            Some((_, label)) => label,
            None if usable_model_text(label) => label,
            None => {
                unlabelled.push(key.to_owned());
                key
            }
        };
        models.push(DiscoveredModel {
            model_key: key.to_owned(),
            label: label.to_owned(),
            efforts: row.efforts,
        });
    }
    if models.is_empty() {
        return from_table(match unusable {
            0 => "the command listed no models".to_owned(),
            _ => "the command listed no model with a usable id".to_owned(),
        });
    }
    warn_unlabelled(provider, &unlabelled);
    let degraded = (unusable > 0).then(|| format!("{unusable} listed models have no usable id"));
    ModelListing {
        models,
        degraded: degraded.into_iter().collect(),
        accounts: None,
    }
}

#[cfg(all(test, unix))]
#[path = "cli_probe_tests.rs"]
mod tests;
