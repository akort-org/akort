//! Starts, attaches to and keeps alive the local `akortd` over local IPC, honoring its update lock, and
//! drives the desktop-only update handoff. The daemon is never killed: UI exits and relaunches leave it running.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use akort_client::{AkortStore, BackendMode, Rpc, v1};

use crate::handoff::{self, ApplyContext, ApplyOutcome, HandoffError, HandoffPlan};
use crate::storage::{
    BRIDGE_TOKEN_FILE, has_valid_bridge_token, mirror_bridge_token, read_verified_bridge_token,
};

pub const UPDATE_LOCK_FILE: &str = "akortd.update.lock";
pub const UPDATE_LOCK_GUARD_FILE: &str = "akortd.update.flock";
pub const SESSION_TOKEN_FILE: &str = "session.token";
#[cfg(windows)]
pub const DAEMON_BINARY_NAME: &str = "akortd.exe";
#[cfg(not(windows))]
pub const DAEMON_BINARY_NAME: &str = "akortd";
pub const DAEMON_BIN_ENV: &str = "AKORTD_BIN";

const START_POLL: Duration = Duration::from_millis(100);
const UPDATE_POLL: Duration = Duration::from_millis(500);
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// After a clean exit (Windows self-update `reexec`) or a released update lock, the successor gets this long to come up before a respawn.
const REEXEC_GRACE: Duration = Duration::from_secs(5);
const STARTUP_DEADLINE: Duration = Duration::from_secs(90);
const UPDATE_WAIT_DEADLINE: Duration = Duration::from_secs(15 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const BRIDGE_MINT_TIMEOUT: Duration = Duration::from_secs(15);
const BACKOFF_INITIAL: Duration = Duration::from_millis(200);
const BACKOFF_MAX: Duration = Duration::from_secs(10);
pub const DEFAULT_OWNER_PRINCIPAL: &str = "owner";
pub const DEFAULT_DEVICE_ID: &str = "desktop-local";
pub const DEFAULT_BRIDGE_PROFILE: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateLockProbe {
    Clear,
    /// A live supervisor holds `akortd.update.flock`: an activation is swapping the daemon right now.
    ActiveUpdateHeld,
    /// `akortd.update.lock` survives with no holder; `akortd`'s boot recovery must roll it back or forward.
    InterruptedUpdate,
}

/// Reads `akortd`'s update lock without creating, modifying or exclusively locking either file.
pub fn probe_update_lock(state_dir: &Path) -> std::io::Result<UpdateLockProbe> {
    let state_file_present = || {
        std::fs::symlink_metadata(state_dir.join(UPDATE_LOCK_FILE))
            .map(|_| true)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(false)
                } else {
                    Err(e)
                }
            })
    };
    let guard = match std::fs::File::open(state_dir.join(UPDATE_LOCK_GUARD_FILE)) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(if state_file_present()? {
                UpdateLockProbe::InterruptedUpdate
            } else {
                UpdateLockProbe::Clear
            });
        }
        Err(err) => return Err(err),
    };
    match guard.try_lock_shared() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(UpdateLockProbe::ActiveUpdateHeld),
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    let interrupted = state_file_present();
    drop(guard);
    Ok(if interrupted? {
        UpdateLockProbe::InterruptedUpdate
    } else {
        UpdateLockProbe::Clear
    })
}

/// `--token-file` if given; local IPC otherwise reads the daemon's `session.token` (a Windows pipe would connect unauthenticated).
pub fn resolve_token_file(
    mode: &BackendMode,
    token_file: Option<&Path>,
    state_dir: &Path,
) -> Option<PathBuf> {
    match (token_file, mode) {
        (Some(path), _) => Some(path.to_path_buf()),
        (None, BackendMode::Unix { .. } | BackendMode::NamedPipe { .. }) => {
            Some(state_dir.join(SESSION_TOKEN_FILE))
        }
        (None, _) => None,
    }
}

/// `akortd` next to the desktop binary, else `$AKORTD_BIN`, else `akortd` on `PATH`.
pub fn locate_akortd(install_path: Option<&Path>, env_bin: Option<OsString>) -> PathBuf {
    if let Some(sibling) = install_path
        .and_then(Path::parent)
        .map(|dir| dir.join(DAEMON_BINARY_NAME))
        .filter(|p| p.is_file())
    {
        return sibling;
    }
    match env_bin.filter(|bin| !bin.is_empty()) {
        Some(bin) => PathBuf::from(bin),
        None => PathBuf::from(DAEMON_BINARY_NAME),
    }
}

/// Never `--listen`: the desktop only ever reaches its daemon over local IPC.
pub fn daemon_args(state_dir: &Path, seed_atlas: bool) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("--state-dir"),
        state_dir.as_os_str().to_owned(),
    ];
    if seed_atlas {
        args.push(OsString::from("--seed-atlas"));
    }
    args
}

/// Puts a child in its own process group so closing or relaunching the UI never signals it.
pub fn detach(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
}

/// The daemon stamps its own environment on every list cursor; peer rows are only consulted when that stamp is absent.
pub fn serving_environment_id(response: &v1::ListEnvironmentsResponse) -> Option<String> {
    if let Some(at) = response.at.as_ref() {
        return Some(at.environment_id.clone()).filter(|id| !id.is_empty());
    }
    response
        .rows
        .iter()
        .find(|e| e.stale_since.is_none() && e.active_roots > 0)
        .or_else(|| response.rows.iter().find(|e| e.stale_since.is_none()))
        .and_then(|e| e.r#ref.as_ref())
        .map(|r| r.id.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildStatus {
    Running,
    Exited { success: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorState {
    Probing,
    WaitingForUpdate,
    Spawning,
    Starting,
    Backoff,
    Attached,
}

/// Everything the supervisor does to the outside world, so every path is testable without real daemons or sleeps.
pub trait SupervisorOps {
    type Child: Send;
    fn probe_update_lock(&self) -> std::io::Result<UpdateLockProbe>;
    /// Ready only once an authenticated connection lists a serving environment; `session.token` alone proves nothing.
    fn probe_health(&self) -> impl Future<Output = Result<(), String>> + Send;
    fn update_status(&self) -> impl Future<Output = Result<v1::UpdateStatus, String>> + Send;
    fn spawn_daemon(&self, program: &Path, args: &[OsString]) -> std::io::Result<Self::Child>;
    fn child_status(&self, child: &mut Self::Child) -> ChildStatus;
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;
    fn now(&self) -> Instant;
    fn observe(&self, _state: SupervisorState) {}
}

#[derive(Debug, Clone, Copy)]
struct Backoff {
    next: Duration,
}

impl Backoff {
    fn new() -> Self {
        Self {
            next: BACKOFF_INITIAL,
        }
    }

    fn take(&mut self) -> Duration {
        let now = self.next;
        self.next = (self.next * 2).min(BACKOFF_MAX);
        now
    }
}

#[derive(Debug, Default)]
struct ReexecGrace {
    update_held: bool,
    until: Option<Instant>,
}

pub struct Supervisor<O: SupervisorOps> {
    ops: O,
    program: PathBuf,
    args: Vec<OsString>,
    /// Dropping a `std::process::Child` never kills it, so `akortd` outlives the UI.
    child: Option<O::Child>,
    backoff: Backoff,
    state: SupervisorState,
}

impl<O: SupervisorOps> Supervisor<O> {
    pub fn new(ops: O, program: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            ops,
            program,
            args,
            child: None,
            backoff: Backoff::new(),
            state: SupervisorState::Probing,
        }
    }

    fn set(&mut self, state: SupervisorState) {
        self.state = state;
        self.ops.observe(state);
    }

    /// Attaches to a healthy daemon, waits out a live update, or starts `akortd`, until it serves or a deadline passes.
    pub async fn ensure_ready(&mut self) -> Result<(), String> {
        self.converge(Some((STARTUP_DEADLINE, UPDATE_WAIT_DEADLINE)))
            .await
    }

    /// One runtime supervision tick: restores a lost daemon with backoff, but never launches during a live update.
    pub async fn keep_alive(&mut self) {
        if self.ops.probe_health().await.is_ok() {
            self.attached();
            return;
        }
        if !matches!(
            self.ops.probe_update_lock(),
            Ok(UpdateLockProbe::ActiveUpdateHeld) | Err(_)
        ) && self.child.is_none()
        {
            self.set(SupervisorState::Backoff);
            let pause = self.backoff.take();
            self.ops.sleep(pause).await;
        }
        let _ = self.converge(None).await;
    }

    fn attached(&mut self) {
        self.backoff = Backoff::new();
        self.set(SupervisorState::Attached);
    }

    async fn converge(&mut self, deadlines: Option<(Duration, Duration)>) -> Result<(), String> {
        self.set(SupervisorState::Probing);
        let (mut started, mut waited_update) = (Duration::ZERO, Duration::ZERO);
        let mut grace = ReexecGrace::default();
        let mut last = self.ops.now();
        loop {
            if self.ops.probe_health().await.is_ok() {
                self.attached();
                return Ok(());
            }
            // Wall-clock time, so slow health probes count against the deadlines too.
            let now = self.ops.now();
            let elapsed = now.saturating_duration_since(last);
            last = now;
            if self.state == SupervisorState::WaitingForUpdate {
                waited_update += elapsed;
            } else {
                started += elapsed;
            }
            if let Some((start_limit, update_limit)) = deadlines {
                if started >= start_limit {
                    return Err(format!(
                        "akortd did not become ready within {start_limit:?}"
                    ));
                }
                if waited_update >= update_limit {
                    return Err(format!(
                        "an akortd update still held its lock after {update_limit:?}"
                    ));
                }
            }
            let pause = self.next_pause(&mut grace, now);
            self.ops.sleep(pause).await;
        }
    }

    fn next_pause(&mut self, grace: &mut ReexecGrace, now: Instant) -> Duration {
        match self.ops.probe_update_lock() {
            Ok(UpdateLockProbe::ActiveUpdateHeld) => {
                grace.update_held = true;
                self.set(SupervisorState::WaitingForUpdate);
                return UPDATE_POLL;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read the akortd update lock; not starting akortd");
                self.set(SupervisorState::WaitingForUpdate);
                return UPDATE_POLL;
            }
            // A released lock means the updated daemon is re-executing, even one we only attached to.
            Ok(UpdateLockProbe::Clear) => {
                if std::mem::take(&mut grace.update_held) {
                    grace.until = Some(now + REEXEC_GRACE);
                }
            }
            // Boot recovery needs `akortd` launched promptly.
            Ok(UpdateLockProbe::InterruptedUpdate) => grace.update_held = false,
        }
        let status = self.child.as_mut().map(|c| self.ops.child_status(c));
        match status {
            Some(ChildStatus::Running) => {
                self.set(SupervisorState::Starting);
                START_POLL
            }
            Some(ChildStatus::Exited { success: true }) => {
                self.child = None;
                grace.until = Some(now + REEXEC_GRACE);
                self.set(SupervisorState::Starting);
                START_POLL
            }
            Some(ChildStatus::Exited { success: false }) => {
                self.child = None;
                self.set(SupervisorState::Backoff);
                self.backoff.take()
            }
            None if grace.until.is_some_and(|until| now < until) => {
                self.set(SupervisorState::Starting);
                START_POLL
            }
            None => {
                self.set(SupervisorState::Spawning);
                match self.ops.spawn_daemon(&self.program, &self.args) {
                    Ok(child) => {
                        self.child = Some(child);
                        self.set(SupervisorState::Starting);
                        START_POLL
                    }
                    Err(error) => {
                        tracing::warn!(%error, program = %self.program.display(), "cannot start akortd");
                        self.set(SupervisorState::Backoff);
                        self.backoff.take()
                    }
                }
            }
        }
    }

    /// Keeps the daemon alive and applies desktop-only updates; returns the swapped binary to relaunch.
    pub async fn watch(&mut self, state_dir: PathBuf, install_path: Option<PathBuf>) -> PathBuf {
        loop {
            self.ops.sleep(WATCH_INTERVAL).await;
            self.keep_alive().await;
            if self.state != SupervisorState::Attached {
                continue;
            }
            let Some(install_path) = install_path.as_ref() else {
                continue;
            };
            if self.handoff_tick(&state_dir, install_path).await {
                return install_path.clone();
            }
        }
    }

    /// Acts on `akortd`'s current update intent once; true once the desktop binary was swapped.
    pub async fn handoff_tick(&mut self, state_dir: &Path, install_path: &Path) -> bool {
        let status = match self.ops.update_status().await {
            Ok(status) => status,
            Err(error) => {
                tracing::debug!(%error, "update status unavailable");
                return false;
            }
        };
        let (state_dir, install_path) = (state_dir.to_path_buf(), install_path.to_path_buf());
        let outcome = match handoff::plan(&status, handoff::CURRENT_DESKTOP_VERSION) {
            HandoffPlan::Idle => return false,
            HandoffPlan::RecoverInstalled { update_id } => {
                let recovered = tokio::task::spawn_blocking(move || {
                    handoff::recover_installed_handoff(&state_dir, &update_id)
                })
                .await;
                if !matches!(recovered, Ok(Ok(true))) {
                    tracing::warn!(?recovered, "could not recover the installed desktop update");
                    return false;
                }
                self.settle().await;
                return false;
            }
            HandoffPlan::Apply { update_id, staged } => tokio::task::spawn_blocking(move || {
                let ctx = ApplyContext {
                    state_dir: &state_dir,
                    install_path: &install_path,
                    current_version: handoff::CURRENT_DESKTOP_VERSION,
                };
                handoff::apply_desktop_handoff(&ctx, &update_id, &staged)
            })
            .await
            .unwrap_or_else(|e| Err(HandoffError::Transient(e.to_string()))),
        };
        match outcome {
            Ok(ApplyOutcome::NotPending) => false,
            Ok(ApplyOutcome::Swapped { version }) => {
                tracing::info!(%version, "desktop updated; relaunching");
                self.settle().await;
                true
            }
            Err(error @ HandoffError::Failed(_)) => {
                tracing::warn!(%error);
                self.settle().await;
                false
            }
            Err(error @ HandoffError::Transient(_)) => {
                tracing::warn!(%error);
                false
            }
        }
    }

    /// `GetUpdateStatus` is where `akortd` reconciles the consumed or failed marker into its SQLite state.
    async fn settle(&self) {
        if let Err(error) = self.ops.update_status().await {
            tracing::warn!(%error, "akortd did not settle the desktop update yet");
        }
    }
}

/// The real world: `akortd` over local IPC, spawned detached with null stdio.
pub struct SystemSupervisorOps {
    pub mode: BackendMode,
    pub token_file: Option<PathBuf>,
    pub state_dir: PathBuf,
}

impl SystemSupervisorOps {
    async fn connect(&self) -> Result<akort_client::ConnectedClient, String> {
        let connect = self.mode.clone().connect_with_token_file(
            self.token_file.as_deref(),
            DEFAULT_OWNER_PRINCIPAL,
            DEFAULT_DEVICE_ID,
        );
        tokio::time::timeout(PROBE_TIMEOUT, connect)
            .await
            .map_err(|_| "timed out connecting to akortd".to_owned())?
            .map_err(|e| e.to_string())
    }
}

impl SupervisorOps for SystemSupervisorOps {
    type Child = std::process::Child;

    fn probe_update_lock(&self) -> std::io::Result<UpdateLockProbe> {
        probe_update_lock(&self.state_dir)
    }

    async fn probe_health(&self) -> Result<(), String> {
        let connected = self.connect().await?;
        let probe = connected
            .client
            .list_environments(v1::ListEnvironmentsRequest::default());
        let response = tokio::time::timeout(PROBE_TIMEOUT, probe)
            .await
            .map_err(|_| "timed out reaching akortd".to_owned())?
            .map_err(|e| e.to_string())?;
        serving_environment_id(&response)
            .map(drop)
            .ok_or_else(|| "akortd reported no serving environment".to_owned())
    }

    async fn update_status(&self) -> Result<v1::UpdateStatus, String> {
        let connected = self.connect().await?;
        let status = connected
            .client
            .get_update_status(v1::GetUpdateStatusRequest::default());
        tokio::time::timeout(PROBE_TIMEOUT, status)
            .await
            .map_err(|_| "timed out reading the update status".to_owned())?
            .map_err(|e| e.to_string())
    }

    /// Null stdin/stdout so a self-updated daemon never hits EPIPE writing to an exited UI.
    fn spawn_daemon(&self, program: &Path, args: &[OsString]) -> std::io::Result<Self::Child> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        detach(&mut command);
        command.spawn()
    }

    fn child_status(&self, child: &mut Self::Child) -> ChildStatus {
        match child.try_wait() {
            Ok(None) => ChildStatus::Running,
            Ok(Some(status)) => ChildStatus::Exited {
                success: status.success(),
            },
            Err(_) => ChildStatus::Exited { success: false },
        }
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Supervises local IPC backends only; remote and Shadow modes return `None` without touching any daemon.
pub async fn ensure_daemon_ready(
    mode: &BackendMode,
    state_dir: &Path,
    token_file: Option<&Path>,
    seed_atlas: bool,
    install_path: Option<&Path>,
) -> Result<Option<Supervisor<SystemSupervisorOps>>, String> {
    if !crate::cli::is_local_ipc(mode) {
        return Ok(None);
    }
    let ops = SystemSupervisorOps {
        mode: mode.clone(),
        token_file: resolve_token_file(mode, token_file, state_dir),
        state_dir: state_dir.to_path_buf(),
    };
    let program = locate_akortd(install_path, std::env::var_os(DAEMON_BIN_ENV));
    let mut supervisor = Supervisor::new(ops, program, daemon_args(state_dir, seed_atlas));
    supervisor.ensure_ready().await?;
    Ok(Some(supervisor))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintedBridgeToken {
    pub token_id: String,
    pub token_path: PathBuf,
    pub expires_at_secs: Option<i64>,
}

/// Abstracts `AkortStore::mint_bridge_token` so bridge pairing logic is unit-testable without a live daemon.
pub trait BridgeTokenMinter {
    fn mint_bridge_token(
        &self,
        profile_id: &str,
        ttl_secs: Option<u32>,
    ) -> Rpc<v1::MintBridgeTokenResponse>;
}

impl BridgeTokenMinter for AkortStore {
    fn mint_bridge_token(
        &self,
        profile_id: &str,
        ttl_secs: Option<u32>,
    ) -> Rpc<v1::MintBridgeTokenResponse> {
        AkortStore::mint_bridge_token(self, profile_id, ttl_secs)
    }
}

/// Calls `MintBridgeToken`, validates the receipt, verifies local `bridge.token`, and mirrors to `output` when set.
pub async fn mint_bridge_token(
    minter: &impl BridgeTokenMinter,
    is_local: bool,
    profile_id: &str,
    ttl_secs: Option<u32>,
    output: Option<&Path>,
) -> Result<MintedBridgeToken, String> {
    let response = tokio::time::timeout(
        BRIDGE_MINT_TIMEOUT,
        minter.mint_bridge_token(profile_id, ttl_secs),
    )
    .await
    .map_err(|_| "timed out minting bridge token".to_owned())?
    .map_err(|e| e.to_string())?;
    if let Some(receipt) = response.receipt.as_ref()
        && receipt.phase != Some(v1::ReceiptPhase::Completed as i32)
    {
        let reason = receipt
            .issue
            .as_ref()
            .and_then(|issue| issue.code)
            .and_then(|code| v1::IssueCode::try_from(code).ok())
            .map(|code| code.as_str_name())
            .unwrap_or("request was not completed");
        return Err(format!("bridge token mint rejected: {reason}"));
    }
    if response.token_id.trim().is_empty() {
        return Err("daemon returned an empty bridge token_id".to_owned());
    }
    if response.token_path.trim().is_empty() {
        return Err("daemon returned an empty bridge token_path".to_owned());
    }
    let daemon_path = PathBuf::from(&response.token_path);
    let final_path = match output {
        Some(dest) => {
            mirror_bridge_token(&daemon_path, dest, &response.token_id)?;
            dest.to_path_buf()
        }
        None => {
            if is_local {
                let (actual_id, _) = read_verified_bridge_token(&daemon_path)?;
                if actual_id != response.token_id {
                    return Err(format!(
                        "{} holds token `{actual_id}`, expected `{}`",
                        daemon_path.display(),
                        response.token_id
                    ));
                }
            }
            daemon_path
        }
    };
    Ok(MintedBridgeToken {
        token_id: response.token_id,
        token_path: final_path,
        expires_at_secs: response.expires_at.map(|ts| ts.seconds),
    })
}

/// Ensures local IPC installs have a valid `<state_dir>/bridge.token` without rotating an existing credential.
pub async fn bootstrap_bridge_token_if_missing(
    mode: &BackendMode,
    state_dir: &Path,
    minter: &impl BridgeTokenMinter,
) -> Result<Option<MintedBridgeToken>, String> {
    if !crate::cli::is_local_ipc(mode) || has_valid_bridge_token(state_dir) {
        return Ok(None);
    }
    let expected_path = state_dir.join(BRIDGE_TOKEN_FILE);
    mint_bridge_token(
        minter,
        true,
        DEFAULT_BRIDGE_PROFILE,
        None,
        Some(&expected_path),
    )
    .await
    .map(Some)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::handoff::tests::TempDir;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[derive(Default)]
    struct World {
        healthy: bool,
        lock: Option<UpdateLockProbe>,
        children: Vec<ChildStatus>,
        spawns: Vec<Vec<OsString>>,
        sleeps: Vec<(SupervisorState, Duration)>,
        states: Vec<SupervisorState>,
        statuses: Vec<v1::UpdateStatus>,
        status_calls: usize,
        clock: Duration,
        probe_cost: Duration,
    }

    type Script = Box<dyn FnMut(&mut World) + Send>;

    #[derive(Clone)]
    struct Fake {
        epoch: Instant,
        world: Arc<Mutex<World>>,
        on_sleep: Arc<Mutex<Script>>,
        on_spawn: Arc<Mutex<Script>>,
    }

    impl Fake {
        fn new(
            on_spawn: impl FnMut(&mut World) + Send + 'static,
            on_sleep: impl FnMut(&mut World) + Send + 'static,
        ) -> Self {
            Self {
                epoch: Instant::now(),
                world: Arc::default(),
                on_sleep: Arc::new(Mutex::new(Box::new(on_sleep))),
                on_spawn: Arc::new(Mutex::new(Box::new(on_spawn))),
            }
        }

        fn world(&self) -> std::sync::MutexGuard<'_, World> {
            self.world.lock().unwrap()
        }

        fn supervisor(&self, seed_atlas: bool) -> Supervisor<Fake> {
            Supervisor::new(
                self.clone(),
                PathBuf::from("/opt/akort/akortd"),
                daemon_args(Path::new("/state"), seed_atlas),
            )
        }

        fn backoffs(&self) -> Vec<Duration> {
            self.world()
                .sleeps
                .iter()
                .filter(|(s, _)| *s == SupervisorState::Backoff)
                .map(|(_, d)| *d)
                .collect()
        }
    }

    impl SupervisorOps for Fake {
        type Child = usize;

        fn probe_update_lock(&self) -> std::io::Result<UpdateLockProbe> {
            Ok(self.world().lock.unwrap_or(UpdateLockProbe::Clear))
        }

        async fn probe_health(&self) -> Result<(), String> {
            let mut world = self.world();
            let cost = world.probe_cost;
            world.clock += cost;
            if world.healthy {
                Ok(())
            } else {
                Err("down".into())
            }
        }

        async fn update_status(&self) -> Result<v1::UpdateStatus, String> {
            let mut world = self.world();
            world.status_calls += 1;
            let next = if world.statuses.len() > 1 {
                world.statuses.remove(0)
            } else {
                world.statuses.first().cloned().unwrap_or_default()
            };
            Ok(next)
        }

        fn spawn_daemon(&self, _program: &Path, args: &[OsString]) -> std::io::Result<usize> {
            let mut world = self.world();
            world.spawns.push(args.to_vec());
            world.children.push(ChildStatus::Running);
            (self.on_spawn.lock().unwrap())(&mut world);
            Ok(world.children.len() - 1)
        }

        fn child_status(&self, child: &mut usize) -> ChildStatus {
            self.world().children[*child]
        }

        async fn sleep(&self, duration: Duration) {
            let mut world = self.world();
            let state = world
                .states
                .last()
                .copied()
                .unwrap_or(SupervisorState::Probing);
            world.sleeps.push((state, duration));
            world.clock += duration;
            (self.on_sleep.lock().unwrap())(&mut world);
        }

        fn now(&self) -> Instant {
            self.epoch + self.world().clock
        }

        fn observe(&self, state: SupervisorState) {
            self.world().states.push(state);
        }
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn spawns_akortd_over_local_ipc_only_with_state_dir() {
        let fake = Fake::new(|_| {}, |w| w.healthy = true);
        let mut sup = fake.supervisor(false);
        block_on(sup.ensure_ready()).unwrap();
        let world = fake.world();
        assert_eq!(world.spawns, vec![os(&["--state-dir", "/state"])]);
        assert!(
            !world.spawns[0]
                .iter()
                .any(|a| a == "--listen" || a == "--seed-atlas")
        );
        assert_eq!(sup.state, SupervisorState::Attached);
    }

    #[test]
    fn seed_atlas_is_passed_only_when_opted_in() {
        let fake = Fake::new(|_| {}, |w| w.healthy = true);
        block_on(fake.supervisor(true).ensure_ready()).unwrap();
        assert_eq!(
            fake.world().spawns,
            vec![os(&["--state-dir", "/state", "--seed-atlas"])]
        );
        assert_eq!(
            daemon_args(Path::new("/s"), false),
            os(&["--state-dir", "/s"])
        );
    }

    #[test]
    fn attaches_to_an_already_healthy_daemon_without_spawning() {
        let fake = Fake::new(|_| panic!("must not spawn"), |_| {});
        fake.world().healthy = true;
        let mut sup = fake.supervisor(false);
        block_on(sup.ensure_ready()).unwrap();
        assert!(fake.world().spawns.is_empty());
        assert!(fake.world().sleeps.is_empty());
        assert_eq!(sup.state, SupervisorState::Attached);
    }

    #[test]
    fn crash_restarts_back_off_exponentially_and_reset_once_healthy() {
        let fake = Fake::new(
            |w| {
                let crashes_before_ready = 6;
                let n = w.children.len();
                if n <= crashes_before_ready {
                    w.children[n - 1] = ChildStatus::Exited { success: false };
                }
            },
            |w| {
                if w.children.len() > 6 && w.children.last() == Some(&ChildStatus::Running) {
                    w.healthy = true;
                }
            },
        );
        let mut sup = fake.supervisor(false);
        block_on(sup.ensure_ready()).unwrap();
        let ms = |v: &[u64]| {
            v.iter()
                .map(|m| Duration::from_millis(*m))
                .collect::<Vec<_>>()
        };
        assert_eq!(fake.backoffs(), ms(&[200, 400, 800, 1600, 3200, 6400]));
        assert_eq!(fake.world().spawns.len(), 7);

        let mut backoff = Backoff::new();
        let capped: Vec<_> = (0..9).map(|_| backoff.take()).collect();
        assert_eq!(capped.last(), Some(&BACKOFF_MAX));

        // The attached daemon dies at runtime: the first respawn waits the initial backoff again.
        fake.world().sleeps.clear();
        fake.world().healthy = false;
        fake.world().children[6] = ChildStatus::Exited { success: false };
        *fake.on_spawn.lock().unwrap() = Box::new(|_| {});
        *fake.on_sleep.lock().unwrap() = Box::new(|w| {
            if w.children.len() > 7 {
                w.healthy = true;
            }
        });
        block_on(sup.keep_alive());
        assert_eq!(fake.backoffs(), ms(&[200]));
        assert_eq!(sup.state, SupervisorState::Attached);
    }

    #[test]
    fn a_held_update_lock_waits_and_attaches_to_the_updated_daemon_without_spawning() {
        let fake = Fake::new(
            |_| panic!("must never launch akortd while an update holds the lock"),
            |w| {
                if w.sleeps.len() == 5 {
                    w.healthy = true;
                }
            },
        );
        fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
        let mut sup = fake.supervisor(false);
        block_on(sup.ensure_ready()).unwrap();
        let world = fake.world();
        assert!(world.spawns.is_empty());
        assert!(
            world
                .sleeps
                .iter()
                .all(|(s, d)| *s == SupervisorState::WaitingForUpdate && *d == UPDATE_POLL)
        );
        assert_eq!(world.states.last(), Some(&SupervisorState::Attached));
    }

    #[test]
    fn a_held_update_lock_at_runtime_never_respawns() {
        let fake = Fake::new(
            |_| panic!("must not spawn during an update"),
            |w| {
                if w.sleeps.len() == 3 {
                    w.lock = Some(UpdateLockProbe::Clear);
                    w.healthy = true;
                }
            },
        );
        fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
        let mut sup = fake.supervisor(false);
        block_on(sup.keep_alive());
        assert!(fake.backoffs().is_empty(), "an update is not a crash");
        assert_eq!(sup.state, SupervisorState::Attached);
    }

    #[test]
    fn an_update_lock_that_never_clears_times_out_without_spawning() {
        let fake = Fake::new(|_| panic!("must not spawn"), |_| {});
        fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
        let err = block_on(fake.supervisor(false).ensure_ready()).unwrap_err();
        assert!(err.contains("update"), "{err}");
    }

    #[test]
    fn an_interrupted_update_spawns_akortd_for_boot_recovery() {
        let fake = Fake::new(
            |w| w.lock = Some(UpdateLockProbe::Clear),
            |w| {
                if !w.spawns.is_empty() {
                    w.healthy = true;
                }
            },
        );
        fake.world().lock = Some(UpdateLockProbe::InterruptedUpdate);
        block_on(fake.supervisor(false).ensure_ready()).unwrap();
        assert_eq!(fake.world().spawns.len(), 1);
    }

    #[test]
    fn a_clean_exit_gets_a_reexec_grace_before_any_respawn() {
        let fake = Fake::new(
            |w| {
                let n = w.children.len();
                w.children[n - 1] = ChildStatus::Exited { success: true };
            },
            |w| {
                if w.sleeps.len() == 10 {
                    w.healthy = true;
                }
            },
        );
        block_on(fake.supervisor(false).ensure_ready()).unwrap();
        assert_eq!(
            fake.world().spawns.len(),
            1,
            "the re-exec'd successor came up"
        );
        assert!(fake.backoffs().is_empty());
    }

    #[test]
    fn a_daemon_that_never_serves_fails_startup_by_deadline() {
        let fake = Fake::new(|_| {}, |_| {});
        let err = block_on(fake.supervisor(false).ensure_ready()).unwrap_err();
        assert!(err.contains("did not become ready"), "{err}");
        assert_eq!(
            fake.world().spawns.len(),
            1,
            "a running child is not respawned"
        );
    }

    #[test]
    fn slow_health_probes_count_against_the_startup_deadline() {
        let fake = Fake::new(|_| {}, |_| {});
        fake.world().probe_cost = PROBE_TIMEOUT;
        let err = block_on(fake.supervisor(false).ensure_ready()).unwrap_err();
        assert!(err.contains("did not become ready"), "{err}");
        let world = fake.world();
        let per_round = PROBE_TIMEOUT + START_POLL;
        assert!(world.clock >= STARTUP_DEADLINE, "{:?}", world.clock);
        assert!(
            world.clock <= STARTUP_DEADLINE + per_round,
            "gave up {:?} past the deadline",
            world.clock - STARTUP_DEADLINE
        );
    }

    #[test]
    fn a_released_update_lock_gives_an_attached_daemon_a_reexec_grace() {
        let fake = Fake::new(
            |_| panic!("must not race the re-exec'd successor"),
            |w| {
                if w.sleeps.len() == 3 {
                    w.lock = Some(UpdateLockProbe::Clear);
                }
                if w.sleeps.len() == 3 + 20 {
                    w.healthy = true;
                }
            },
        );
        fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
        let mut sup = fake.supervisor(false);
        block_on(sup.ensure_ready()).unwrap();
        assert!(fake.world().spawns.is_empty());
        assert_eq!(sup.state, SupervisorState::Attached);

        // A successor that never comes up is replaced once the grace runs out.
        let fake = Fake::new(
            |w| w.healthy = true,
            |w| {
                if w.sleeps.len() == 3 {
                    w.lock = Some(UpdateLockProbe::Clear);
                }
            },
        );
        fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
        block_on(fake.supervisor(false).keep_alive());
        let world = fake.world();
        assert_eq!(world.spawns.len(), 1);
        let after_release: Duration = world.sleeps[3..].iter().map(|(_, d)| *d).sum();
        assert!(after_release >= REEXEC_GRACE, "{after_release:?}");
    }

    #[test]
    fn dropping_the_supervisor_leaves_its_daemon_running() {
        let fake = Fake::new(|_| {}, |w| w.healthy = true);
        let mut sup = fake.supervisor(false);
        block_on(sup.ensure_ready()).unwrap();
        drop(sup);
        assert_eq!(fake.world().children, vec![ChildStatus::Running]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawned_daemon_is_detached_and_survives_the_supervisor() {
        let dir = TempDir::new("detach");
        let ops = SystemSupervisorOps {
            mode: BackendMode::local_unix(dir.path()),
            token_file: None,
            state_dir: dir.path().to_path_buf(),
        };
        let child = ops
            .spawn_daemon(Path::new("sleep"), &os(&["30"]))
            .expect("spawn sleep");
        let pid = child.id();
        drop(child);
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("still alive");
        let pgid: u32 = stat
            .rsplit(')')
            .next()
            .unwrap()
            .split_whitespace()
            .nth(2)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(pgid, pid, "own process group");
        let fds = std::fs::read_link(format!("/proc/{pid}/fd/1")).unwrap();
        assert_eq!(
            fds,
            PathBuf::from("/dev/null"),
            "stdout is never piped to the UI"
        );
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }

    #[test]
    fn probe_update_lock_reads_both_files_without_creating_them() {
        let dir = TempDir::new("probe-lock");
        let state = dir.path();
        assert_eq!(probe_update_lock(state).unwrap(), UpdateLockProbe::Clear);
        assert!(
            !state.join(UPDATE_LOCK_GUARD_FILE).exists(),
            "never created"
        );

        std::fs::write(state.join(UPDATE_LOCK_FILE), b"{}").unwrap();
        assert_eq!(
            probe_update_lock(state).unwrap(),
            UpdateLockProbe::InterruptedUpdate
        );

        let guard = std::fs::File::create(state.join(UPDATE_LOCK_GUARD_FILE)).unwrap();
        assert_eq!(
            probe_update_lock(state).unwrap(),
            UpdateLockProbe::InterruptedUpdate
        );
        guard.lock().unwrap();
        assert_eq!(
            probe_update_lock(state).unwrap(),
            UpdateLockProbe::ActiveUpdateHeld
        );
        guard.unlock().unwrap();
        std::fs::remove_file(state.join(UPDATE_LOCK_FILE)).unwrap();
        assert_eq!(probe_update_lock(state).unwrap(), UpdateLockProbe::Clear);
        assert!(!state.join(UPDATE_LOCK_FILE).exists(), "never re-created");
    }

    #[test]
    fn local_ipc_token_defaults_to_the_state_dir_session_token() {
        let state = Path::new("/s");
        let pipe = BackendMode::NamedPipe {
            name: r"\\.\pipe\akortd-S-1".into(),
        };
        assert_eq!(
            resolve_token_file(&pipe, None, state),
            Some(state.join("session.token"))
        );
        assert_eq!(
            resolve_token_file(&BackendMode::local_unix(state), None, state),
            Some(state.join("session.token"))
        );
        assert_eq!(
            resolve_token_file(&pipe, Some(Path::new("/t")), state),
            Some(PathBuf::from("/t"))
        );
        assert_eq!(resolve_token_file(&BackendMode::Shadow, None, state), None);
    }

    #[test]
    fn remote_and_shadow_backends_bypass_supervision() {
        for mode in [
            BackendMode::Shadow,
            BackendMode::Grpc {
                endpoint: "grpc://127.0.0.1:1".into(),
            },
            BackendMode::parse("grpcs://studio.tailnet:7443").unwrap(),
            BackendMode::parse("coord+wss://relay.example.org/v3/tunnel").unwrap(),
        ] {
            let dir = TempDir::new("bypass");
            let out = block_on(ensure_daemon_ready(&mode, dir.path(), None, false, None)).unwrap();
            assert!(out.is_none());
        }
    }

    #[test]
    fn akortd_is_found_next_to_the_desktop_then_env_then_path() {
        let dir = TempDir::new("locate");
        let install = dir.path().join("akort-desktop");
        assert_eq!(
            locate_akortd(Some(&install), Some("/custom/akortd".into())),
            PathBuf::from("/custom/akortd")
        );
        assert_eq!(
            locate_akortd(Some(&install), None),
            PathBuf::from(DAEMON_BINARY_NAME)
        );
        assert_eq!(
            locate_akortd(None, Some("".into())),
            PathBuf::from(DAEMON_BINARY_NAME)
        );
        std::fs::write(dir.path().join(DAEMON_BINARY_NAME), b"").unwrap();
        assert_eq!(
            locate_akortd(Some(&install), Some("/custom/akortd".into())),
            dir.path().join(DAEMON_BINARY_NAME)
        );
    }

    fn applying(version: &str) -> v1::UpdateStatus {
        v1::UpdateStatus {
            phase: Some(v1::UpdatePhase::Applying as i32),
            pending_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
            active_update_id: Some("upd-1".into()),
            staged: Some(v1::UpdateCandidate {
                version: version.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn installed_version_recovery_settles_through_update_status() {
        let dir = TempDir::new("watch-recover");
        let updates = dir.path().join(handoff::UPDATES_DIR);
        std::fs::create_dir_all(&updates).unwrap();
        std::fs::write(updates.join(handoff::HANDOFF_FILE), b"{}").unwrap();
        let fake = Fake::new(|_| {}, |_| {});
        fake.world().statuses = vec![
            applying(handoff::CURRENT_DESKTOP_VERSION),
            v1::UpdateStatus::default(),
        ];
        let mut sup = fake.supervisor(false);
        let swapped = block_on(sup.handoff_tick(dir.path(), &dir.path().join("akort-desktop")));
        assert!(!swapped);
        assert_eq!(fake.world().status_calls, 2, "status read, then settle");
        assert!(!updates.join(handoff::HANDOFF_FILE).exists());
        let consumed = std::fs::read(updates.join(handoff::CONSUMED_FILE)).unwrap();
        assert_eq!(
            handoff::json::parse_string_list(&consumed).unwrap(),
            vec!["upd-1"]
        );
    }

    #[test]
    fn idle_status_never_touches_the_state_dir() {
        let dir = TempDir::new("watch-idle");
        let fake = Fake::new(|_| {}, |_| {});
        let mut sup = fake.supervisor(false);
        assert!(!block_on(
            sup.handoff_tick(dir.path(), &dir.path().join("akort-desktop"))
        ));
        assert_eq!(fake.world().status_calls, 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn serving_host_comes_from_the_cursor_not_a_local_peer_row() {
        let row = |id: &str, active_roots| v1::Environment {
            r#ref: Some(v1::Ref {
                id: id.to_owned(),
                ..Default::default()
            }),
            active_roots,
            ..Default::default()
        };
        let stamped = v1::ListEnvironmentsResponse {
            rows: vec![row("env-local", 3), row("env-custom-host", 0)],
            page: None,
            at: Some(v1::Cursor {
                environment_id: "env-custom-host".to_owned(),
                ..Default::default()
            }),
        };
        assert_eq!(
            serving_environment_id(&stamped).as_deref(),
            Some("env-custom-host")
        );
        let empty_stamp = v1::ListEnvironmentsResponse {
            rows: vec![row("env-local", 3)],
            page: None,
            at: Some(v1::Cursor::default()),
        };
        assert_eq!(serving_environment_id(&empty_stamp), None);
        let rows_only = v1::ListEnvironmentsResponse {
            rows: vec![row("env-idle", 0), row("env-busy", 2)],
            page: None,
            at: None,
        };
        assert_eq!(
            serving_environment_id(&rows_only).as_deref(),
            Some("env-busy")
        );
    }

    type MintReplyFn = Box<
        dyn FnMut(
                &str,
                Option<u32>,
            ) -> Result<v1::MintBridgeTokenResponse, akort_client::ClientError>
            + Send,
    >;

    struct FakeMinter {
        calls: Mutex<Vec<(String, Option<u32>)>>,
        reply: Mutex<MintReplyFn>,
    }

    impl FakeMinter {
        fn new(
            f: impl FnMut(
                &str,
                Option<u32>,
            ) -> Result<v1::MintBridgeTokenResponse, akort_client::ClientError>
            + Send
            + 'static,
        ) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                reply: Mutex::new(Box::new(f)),
            }
        }

        fn calls(&self) -> Vec<(String, Option<u32>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl BridgeTokenMinter for FakeMinter {
        fn mint_bridge_token(
            &self,
            profile_id: &str,
            ttl_secs: Option<u32>,
        ) -> Rpc<v1::MintBridgeTokenResponse> {
            self.calls
                .lock()
                .unwrap()
                .push((profile_id.to_owned(), ttl_secs));
            let res = (self.reply.lock().unwrap())(profile_id, ttl_secs);
            Box::pin(async move { res })
        }
    }

    fn completed_mint_response(token_id: &str, path: &Path) -> v1::MintBridgeTokenResponse {
        v1::MintBridgeTokenResponse {
            token_id: token_id.to_owned(),
            token_path: path.display().to_string(),
            expires_at: None,
            receipt: Some(v1::Receipt {
                phase: Some(v1::ReceiptPhase::Completed as i32),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn mint_bridge_token_verifies_daemon_file_and_mirrors_privately() {
        let dir = TempDir::new("mint-ok");
        let daemon_token = dir.path().join(BRIDGE_TOKEN_FILE);
        let mirror_dest = dir.path().join("browser-host").join(BRIDGE_TOKEN_FILE);
        let bearer = format!("akort-bridge:tok-99:{}", "cd".repeat(32));
        let daemon_token_for_cb = daemon_token.clone();
        let bearer_for_cb = bearer.clone();
        let minter = FakeMinter::new(move |_, _| {
            crate::storage::write_private_atomic(&daemon_token_for_cb, bearer_for_cb.as_bytes())
                .unwrap();
            Ok(completed_mint_response("tok-99", &daemon_token_for_cb))
        });

        let minted = block_on(mint_bridge_token(
            &minter,
            true,
            "work",
            Some(3600),
            Some(&mirror_dest),
        ))
        .unwrap();
        assert_eq!(minted.token_id, "tok-99");
        assert_eq!(minted.token_path, mirror_dest);
        assert_eq!(minted.expires_at_secs, None);
        assert_eq!(minter.calls(), vec![("work".to_owned(), Some(3600))]);
        assert_eq!(std::fs::read_to_string(&mirror_dest).unwrap(), bearer);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&mirror_dest)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn mint_bridge_token_rejects_failed_receipt_and_mismatched_file() {
        let dir = TempDir::new("mint-reject");
        let rejected = FakeMinter::new(|_, _| {
            Ok(v1::MintBridgeTokenResponse {
                token_id: String::new(),
                token_path: String::new(),
                expires_at: None,
                receipt: Some(v1::Receipt {
                    phase: Some(v1::ReceiptPhase::Rejected as i32),
                    issue: Some(v1::Issue {
                        code: Some(v1::IssueCode::PermissionDenied as i32),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })
        });
        let err = block_on(mint_bridge_token(&rejected, true, "default", None, None)).unwrap_err();
        assert!(err.contains("ISSUE_CODE_PERMISSION_DENIED"), "{err}");

        let path = dir.path().join(BRIDGE_TOKEN_FILE);
        crate::storage::write_private_atomic(
            &path,
            format!("akort-bridge:other:{}", "aa".repeat(32)).as_bytes(),
        )
        .unwrap();
        let path_cb = path.clone();
        let mismatch = FakeMinter::new(move |_, _| Ok(completed_mint_response("tok-1", &path_cb)));
        let err = block_on(mint_bridge_token(&mismatch, true, "default", None, None)).unwrap_err();
        assert!(err.contains("expected `tok-1`"), "{err}");
    }

    #[test]
    fn bootstrap_bridge_token_mints_only_when_missing_on_local_ipc() {
        let dir = TempDir::new("bootstrap-bridge");
        let token_path = dir.path().join(BRIDGE_TOKEN_FILE);
        let token_path_cb = token_path.clone();
        let minter = FakeMinter::new(move |_, _| {
            let bearer = format!("akort-bridge:tok-init:{}", "ef".repeat(32));
            crate::storage::write_private_atomic(&token_path_cb, bearer.as_bytes()).unwrap();
            Ok(completed_mint_response("tok-init", &token_path_cb))
        });

        assert!(
            block_on(bootstrap_bridge_token_if_missing(
                &BackendMode::Shadow,
                dir.path(),
                &minter
            ))
            .unwrap()
            .is_none()
        );
        assert!(minter.calls().is_empty());

        let local = BackendMode::local_ipc(dir.path()).unwrap();
        let first = block_on(bootstrap_bridge_token_if_missing(
            &local,
            dir.path(),
            &minter,
        ))
        .unwrap()
        .expect("first local connect mints bridge.token");
        assert_eq!(first.token_id, "tok-init");
        assert_eq!(minter.calls().len(), 1);

        let second = block_on(bootstrap_bridge_token_if_missing(
            &local,
            dir.path(),
            &minter,
        ))
        .unwrap();
        assert!(
            second.is_none(),
            "existing valid bridge.token is never rotated on reconnect"
        );
        assert_eq!(minter.calls().len(), 1);
    }
}
