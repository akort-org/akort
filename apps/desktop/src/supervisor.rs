//! Starts, attaches to and keeps alive the local `akortd` over local IPC, honoring its update lock, and
//! drives the desktop-only update handoff. The daemon is never killed: UI exits and relaunches leave it running.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use akort_client::{AkortStore, BackendMode, Rpc, v1};

use crate::handoff::{self, ApplyContext, ApplyOutcome, HandoffError, HandoffPlan};
use crate::ownership::Ownership;
use crate::quit_fence::QuitFence;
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

mod daemon_args;

pub use daemon_args::DaemonArgs;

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

/// The daemon stamps its own environment on every list cursor; rows may be of peers.
pub fn serving_environment_id(response: &v1::ListEnvironmentsResponse) -> Option<String> {
    let at = response.at.as_ref()?;
    Some(at.environment_id.clone()).filter(|id| !id.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildStatus {
    Running,
    /// Without a code when a signal ended it or its status is unreadable.
    Exited {
        code: Option<i32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorState {
    Probing,
    WaitingForUpdate,
    Spawning,
    Starting,
    Backoff,
    Attached,
    /// An akortd that is not known to be ours went away; another one must not take its place.
    ForeignDaemonGone,
    /// The tray's Quit ended this UI; no akortd is started any more.
    QuitRequested,
}

/// How a start or a watch that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Readiness {
    Attached,
    QuitRequested,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEnd {
    /// The desktop binary was swapped and must be relaunched.
    Swapped(PathBuf),
    QuitRequested,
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
    /// Whether the tray's Quit came after this process started.
    fn quit_requested(&self) -> bool;
    /// Whether the owner lets agents run without a sandbox, as saved right now.
    fn local_trust(&self) -> bool;
    /// Whose akortd answers, or answered last, at the endpoint.
    fn ownership(&self) -> Ownership;
    /// akortd answered; `own_child` when the one we started is still running.
    fn answered(&self, own_child: bool);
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
    args: DaemonArgs,
    /// Dropping a `std::process::Child` never kills it, so `akortd` outlives the UI.
    child: Option<O::Child>,
    backoff: Backoff,
    state: SupervisorState,
}

impl<O: SupervisorOps> Supervisor<O> {
    pub fn new(ops: O, program: PathBuf, args: DaemonArgs) -> Self {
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
    pub async fn ensure_ready(&mut self) -> Result<Readiness, String> {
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
        let status = self.child.as_mut().map(|c| self.ops.child_status(c));
        match status {
            // A clean exit stays: the re-exec grace of a later restart starts from it.
            None | Some(ChildStatus::Running | ChildStatus::Exited { code: Some(0) }) => {}
            Some(ChildStatus::Exited { code }) => self.child_failed(code),
        }
        self.ops.answered(status == Some(ChildStatus::Running));
        self.backoff = Backoff::new();
        self.set(SupervisorState::Attached);
    }

    fn child_failed(&mut self, code: Option<i32>) {
        self.child = None;
        tracing::warn!(
            code = "akortd_exited",
            exit_code = ?code,
            program = %self.program.display(),
            "the akortd this desktop started ended with a failure"
        );
    }

    async fn converge(
        &mut self,
        deadlines: Option<(Duration, Duration)>,
    ) -> Result<Readiness, String> {
        self.set(SupervisorState::Probing);
        let (mut started, mut waited_update) = (Duration::ZERO, Duration::ZERO);
        let mut grace = ReexecGrace::default();
        let mut last = self.ops.now();
        loop {
            let Err(probe_error) = self.ops.probe_health().await else {
                self.attached();
                return Ok(Readiness::Attached);
            };
            // Before anything below may start akortd: it is gone because the owner quit it.
            if self.ops.quit_requested() {
                self.set(SupervisorState::QuitRequested);
                return Ok(Readiness::QuitRequested);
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
            if deadlines.is_some() && started >= REEXEC_GRACE && !self.ops.ownership().may_start() {
                return Err(format!(
                    "no akortd answers at this endpoint, and it is not the one of this state directory (last probe: {probe_error})"
                ));
            }
            if let Some((start_limit, update_limit)) = deadlines {
                if started >= start_limit {
                    return Err(format!(
                        "akortd did not become ready within {start_limit:?} (last probe: {probe_error})"
                    ));
                }
                if waited_update >= update_limit {
                    return Err(format!(
                        "an akortd update still held its lock after {update_limit:?} (last probe: {probe_error})"
                    ));
                }
            }
            let pause = self.next_pause(&mut grace, now);
            self.ops.sleep(pause).await;
        }
    }

    fn next_pause(&mut self, grace: &mut ReexecGrace, now: Instant) -> Duration {
        // The update lock and our child belong to our state directory, so neither says anything here.
        let ownership = self.ops.ownership();
        if !ownership.may_start() {
            if self.state != SupervisorState::ForeignDaemonGone {
                tracing::warn!(
                    code = "foreign_akortd_gone",
                    ?ownership,
                    "an akortd not known to serve our state directory stopped; waiting for it instead of starting ours"
                );
            }
            self.set(SupervisorState::ForeignDaemonGone);
            return WATCH_INTERVAL;
        }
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
            Some(ChildStatus::Exited { code: Some(0) }) => {
                self.child = None;
                grace.until = Some(now + REEXEC_GRACE);
                self.set(SupervisorState::Starting);
                START_POLL
            }
            Some(ChildStatus::Exited { code }) => {
                self.child_failed(code);
                self.set(SupervisorState::Backoff);
                self.backoff.take()
            }
            None if grace.until.is_some_and(|until| now < until) => {
                self.set(SupervisorState::Starting);
                START_POLL
            }
            None => {
                self.set(SupervisorState::Spawning);
                // Read at every start: the owner may have changed it since the last one.
                let args = self.args.clone().with_local_trust(self.ops.local_trust());
                match self.ops.spawn_daemon(&self.program, &args.current()) {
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

    /// Keeps the daemon alive and applies desktop-only updates until this UI has to relaunch or quit.
    pub async fn watch(&mut self, state_dir: PathBuf, install_path: Option<PathBuf>) -> WatchEnd {
        loop {
            self.ops.sleep(WATCH_INTERVAL).await;
            self.keep_alive().await;
            if self.state == SupervisorState::QuitRequested {
                return WatchEnd::QuitRequested;
            }
            if self.state != SupervisorState::Attached {
                continue;
            }
            let Some(install_path) = install_path.as_ref() else {
                continue;
            };
            if self.handoff_tick(&state_dir, install_path).await {
                return WatchEnd::Swapped(install_path.clone());
            }
        }
    }

    /// Acts on `akortd`'s current update intent once; true once the desktop binary was swapped.
    pub async fn handoff_tick(&mut self, state_dir: &Path, install_path: &Path) -> bool {
        // Its update intent is about files in its own state directory.
        if self.ops.ownership() != Ownership::Ours {
            tracing::debug!("no desktop update from an akortd that is not known to be ours");
            return false;
        }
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
    pub fence: QuitFence,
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
                code: status.code(),
            },
            Err(error) => {
                tracing::warn!(%error, "cannot read how akortd ended");
                ChildStatus::Exited { code: None }
            }
        }
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }

    /// The clock `sleep` runs on.
    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }

    fn quit_requested(&self) -> bool {
        self.fence.quit_requested()
    }

    fn local_trust(&self) -> bool {
        crate::local_trust_pref::load(&self.state_dir).0
    }

    fn ownership(&self) -> Ownership {
        self.fence.owner().get()
    }

    fn answered(&self, own_child: bool) {
        self.fence.owner().answered(own_child);
    }
}

/// The supervisor of a local akortd, before anything was probed or started; `None` for remote and Shadow modes.
pub fn supervise(
    mode: &BackendMode,
    token_file: Option<&Path>,
    install_path: Option<&Path>,
    args: DaemonArgs,
    fence: &QuitFence,
) -> Option<Supervisor<SystemSupervisorOps>> {
    if !crate::cli::is_local_ipc(mode) {
        return None;
    }
    let state_dir = fence.state_dir();
    let ops = SystemSupervisorOps {
        mode: mode.clone(),
        token_file: resolve_token_file(mode, token_file, state_dir),
        state_dir: state_dir.to_path_buf(),
        fence: fence.clone(),
    };
    let program = locate_akortd(install_path, std::env::var_os(DAEMON_BIN_ENV));
    Some(Supervisor::new(ops, program, args))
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
mod tests;
