#[cfg(target_os = "linux")]
mod cli_program;
pub mod egress;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

#[cfg(unix)]
use command_fds::{CommandFdExt, FdMapping};
use tokio::process::{Child, Command};
use zeroize::Zeroizing;

use crate::daemon::{SESSION_TOKEN_FILE, UNIX_SOCKET_FILE};
use crate::process::cgroup::ProcsFd;

#[cfg(unix)]
pub type OwnedHandle = std::os::fd::OwnedFd;
#[cfg(not(unix))]
#[derive(Debug, Default)]
pub struct OwnedHandle(());

pub const DEFAULT_BWRAP_BINARY: &str = "/usr/bin/bwrap";
pub const ENV_AGENT_ID: &str = "AKORT_AGENT_ID";
pub const ENV_WORKTREE: &str = "AKORT_WORKTREE";
pub const ENV_MCP_SOCK: &str = "AKORT_MCP_SOCK";
pub const ENV_EGRESS_SOCK: &str = "AKORT_EGRESS_SOCK";
pub const ENV_AGENT_TOKEN: &str = "AKORT_AGENT_TOKEN";

/// Loopback port the in-sandbox egress forwarder listens on; the netns is private so it is constant.
pub const EGRESS_FORWARDER_PORT: u16 = 3128;
// Child-local fd numbers: every other daemon fd is swept, these are remapped in `pre_exec`.
#[cfg(target_os = "linux")]
const TOKEN_CHILD_FD: i32 = 3;
#[cfg(target_os = "linux")]
const STATUS_CHILD_FD: i32 = 4;
#[cfg(target_os = "linux")]
const FORWARDER_READY_READ_CHILD_FD: i32 = 5;
#[cfg(target_os = "linux")]
const FORWARDER_READY_WRITE_CHILD_FD: i32 = 6;
#[cfg(target_os = "linux")]
const SECCOMP_CHILD_FD: i32 = 7;
#[cfg(target_os = "linux")]
const SCOPE_JOIN_CHILD_FD: i32 = 8;
/// The one slot an inherited fd is handed in at; the trampoline never names an fd above 9 (dash rejects them).
const INHERITED_CHILD_FD: i32 = 9;
const LAUNCH_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

const DEFAULT_ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "LC_ALL", "TERM", "TZ"];
const AGENT_HOME_ROOT: &str = "agent-home";
const FORBIDDEN_HOST_FILES: &[&str] = &[SESSION_TOKEN_FILE, UNIX_SOCKET_FILE, "akortd.sqlite3"];

#[derive(Debug, thiserror::Error)]
pub enum ContainmentError {
    #[error("OS worker containment unavailable: {reason}")]
    ContainmentUnavailable { reason: String },
    #[error("invalid worker sandbox spec: {0}")]
    InvalidSpec(String),
    #[error("worker launch refused: {reason}")]
    LaunchRefused { reason: String },
    /// The launcher exited before acknowledging its cgroup join: nothing past it ever ran.
    #[error("lease scope join refused: {reason}")]
    JoinRefused { reason: String },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("daemon: {0}")]
    Daemon(#[from] crate::DaemonError),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NetworkMode {
    #[default]
    Offline,
    EgressProxy {
        egress_sock_path: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainmentMode {
    Contained,
    UncontainedOverride,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerPlatform {
    Linux,
    MacOs,
    Windows,
    Other,
}

impl WorkerPlatform {
    pub const fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            Self::Other
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Linux => "Linux",
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
            Self::Other => "this platform",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainmentDecision {
    /// Linux OS-level bwrap containment is required (probe and launch contained, or explicit override if bwrap unavailable).
    RequireOsContainment,
    /// Non-Linux (macOS/Windows) explicit local-trust opt-in is enabled.
    LocalTrustUncontained { platform: WorkerPlatform },
}

#[derive(Debug, Clone)]
pub struct ContainmentProbe {
    pub bwrap_binary: PathBuf,
    pub seccomp_enabled: bool,
    pub disable_userns: bool,
}

#[derive(Debug, Clone)]
pub struct ContainmentPolicy {
    pub allow_uncontained_local_workers: bool,
    pub bwrap_binary: PathBuf,
    pub enable_seccomp: bool,
    pub disable_userns: bool,
    pub extra_ro_paths: Vec<PathBuf>,
}

impl Default for ContainmentPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl ContainmentPolicy {
    pub fn new() -> Self {
        Self {
            allow_uncontained_local_workers: false,
            bwrap_binary: PathBuf::from(DEFAULT_BWRAP_BINARY),
            enable_seccomp: true,
            disable_userns: true,
            extra_ro_paths: Vec::new(),
        }
    }

    pub fn with_allow_uncontained_local_workers(mut self, allow: bool) -> Self {
        self.allow_uncontained_local_workers = allow;
        self
    }

    pub fn with_bwrap_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap_binary = path.into();
        self
    }

    pub fn with_seccomp(mut self, enable: bool) -> Self {
        self.enable_seccomp = enable;
        self
    }

    pub fn with_disable_userns(mut self, disable: bool) -> Self {
        self.disable_userns = disable;
        self
    }

    pub fn with_extra_ro_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.extra_ro_paths.push(path.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct WorkerSandboxSpec {
    pub agent_id: String,
    pub worktree_path: PathBuf,
    pub allowed_ro_paths: Vec<PathBuf>,
    /// The worker's own CLI, an absolute path or a bare name on `PATH`; mounted read-only wherever it is installed.
    pub cli_program: Option<PathBuf>,
    /// Canonical regular files inside `$STATE_DIR/launch_context/` bound read-only into the sandbox.
    pub ro_state_files: Vec<PathBuf>,
    pub rw_paths: Vec<PathBuf>,
    /// Bound writable at the same path, before the read-only binds, so a read-only path nested inside stays read-only.
    pub allowed_rw_paths: Vec<PathBuf>,
    pub agent_socket_dir: PathBuf,
    pub mcp_sock_path: Option<PathBuf>,
    pub agent_bearer_token: Option<Zeroizing<String>>,
    /// Sealed memfd from [`seal_agent_token`]; stays CLOEXEC in the daemon and is reopened per launch.
    pub agent_token_fd: Option<Arc<OwnedHandle>>,
    /// `akort-mcp-bridge` binary run inside the sandbox as the loopback egress forwarder.
    pub egress_forwarder: Option<PathBuf>,
    pub allow_uncontained_local_workers: bool,
    pub network_mode: NetworkMode,
    pub max_rss_bytes: Option<u64>,
    pub env_allowlist: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    /// Handed to the program at fd [`INHERITED_CHILD_FD`]; at most one.
    pub inherited_fds: Vec<Arc<OwnedHandle>>,
    pub scope_join: Option<ScopeJoin>,
    /// Argv run in front of bubblewrap that places itself in its own cgroup and gates the exec (S7 `__lane-shim`).
    pub launcher_prefix: Vec<OsString>,
    /// Outermost supervisor argv (e.g. `akort-shim`) wrapped around scope-join, launcher_prefix, bwrap, or uncontained launches.
    pub supervisor: Vec<OsString>,
}

/// What became of a launch's lease scope join; unset means the launch never attempted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOutcome {
    /// The launcher acknowledged its `cgroup.procs` write before exec: the whole tree is inside the scope.
    Joined,
    /// The launcher provably exited before acknowledging; nothing past it ran.
    Refused,
    /// No acknowledgement within the deadline; the launcher may have joined.
    Unconfirmed,
}

/// A scope's open `cgroup.procs` handed to a trusted launcher that joins before bubblewrap forks, and the outcome
/// the launch records for its caller. One per launch attempt.
#[derive(Clone)]
pub struct ScopeJoin {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    procs: Arc<ProcsFd>,
    outcome: Arc<OnceLock<JoinOutcome>>,
}

impl ScopeJoin {
    pub fn new(procs: ProcsFd) -> Self {
        Self {
            procs: Arc::new(procs),
            outcome: Arc::default(),
        }
    }

    pub fn outcome(&self) -> Option<JoinOutcome> {
        self.outcome.get().copied()
    }

    fn settle(&self, outcome: JoinOutcome) {
        let _ = self.outcome.set(outcome);
    }
}

impl PartialEq for ScopeJoin {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.outcome, &other.outcome)
    }
}

impl Eq for ScopeJoin {}

impl std::fmt::Debug for ScopeJoin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopeJoin")
            .field("outcome", &self.outcome())
            .finish_non_exhaustive()
    }
}

impl WorkerSandboxSpec {
    pub fn new(
        agent_id: impl Into<String>,
        worktree_path: impl Into<PathBuf>,
        agent_socket_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            worktree_path: worktree_path.into(),
            allowed_ro_paths: Vec::new(),
            cli_program: None,
            ro_state_files: Vec::new(),
            rw_paths: Vec::new(),
            allowed_rw_paths: Vec::new(),
            agent_socket_dir: agent_socket_dir.into(),
            mcp_sock_path: None,
            agent_bearer_token: None,
            agent_token_fd: None,
            egress_forwarder: None,
            allow_uncontained_local_workers: false,
            network_mode: NetworkMode::Offline,
            max_rss_bytes: None,
            env_allowlist: DEFAULT_ENV_ALLOWLIST
                .iter()
                .map(|key| (*key).to_owned())
                .collect(),
            extra_env: BTreeMap::new(),
            inherited_fds: Vec::new(),
            scope_join: None,
            launcher_prefix: Vec::new(),
            supervisor: Vec::new(),
        }
    }

    pub fn with_allowed_ro_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.allowed_ro_paths.push(path.into());
        self
    }

    pub fn with_cli_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.cli_program = Some(program.into());
        self
    }

    pub fn with_ro_state_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.ro_state_files.push(path.into());
        self
    }

    /// Same-path rw bind; must lie inside [`agent_home_dir`] with no symlink components.
    pub fn with_rw_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.rw_paths.push(path.into());
        self
    }

    pub fn with_allowed_rw_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.allowed_rw_paths.push(path.into());
        self
    }

    pub fn with_mcp_sock_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.mcp_sock_path = Some(path.into());
        self
    }

    pub fn with_agent_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.agent_bearer_token = Some(Zeroizing::new(token.into()));
        self
    }

    pub fn with_agent_token_fd(mut self, fd: OwnedHandle) -> Self {
        self.agent_token_fd = Some(Arc::new(fd));
        self
    }

    /// Requires `NetworkMode::EgressProxy`; exports `HTTPS_PROXY`/`HTTP_PROXY` once the forwarder is ready.
    pub fn with_egress_forwarder(mut self, bridge_binary: impl Into<PathBuf>) -> Self {
        self.egress_forwarder = Some(bridge_binary.into());
        self
    }

    pub fn with_allow_uncontained_local_workers(mut self, allow: bool) -> Self {
        self.allow_uncontained_local_workers = allow;
        self
    }

    pub fn with_network_mode(mut self, mode: NetworkMode) -> Self {
        self.network_mode = mode;
        self
    }

    pub fn with_max_rss_bytes(mut self, bytes: u64) -> Self {
        self.max_rss_bytes = Some(bytes);
        self
    }

    pub fn with_env_allowlist(mut self, keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.env_allowlist = keys.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_extra_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_env.insert(key.into(), value.into());
        self
    }

    pub fn with_inherited_fd(mut self, fd: OwnedHandle) -> Self {
        self.inherited_fds.push(Arc::new(fd));
        self
    }

    pub fn with_scope_join(mut self, join: Option<ScopeJoin>) -> Self {
        self.scope_join = join;
        self
    }

    pub fn with_launcher_prefix(
        mut self,
        prefix: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        self.launcher_prefix = prefix.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_supervisor(mut self, argv: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.supervisor = argv.into_iter().map(Into::into).collect();
        self
    }
}

pub struct SpawnIo {
    pub stdin: Stdio,
    pub stdout: Stdio,
    pub stderr: Stdio,
}

impl Default for SpawnIo {
    fn default() -> Self {
        Self::piped()
    }
}

impl SpawnIo {
    pub fn piped() -> Self {
        Self {
            stdin: Stdio::null(),
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
        }
    }

    pub fn inherit() -> Self {
        Self {
            stdin: Stdio::inherit(),
            stdout: Stdio::inherit(),
            stderr: Stdio::inherit(),
        }
    }
}

pub struct ContainedChild {
    pub child: Child,
    pub mode: ContainmentMode,
}

impl ContainedChild {
    /// Best-effort [`ContainedChild::try_kill_process_group`]; elsewhere than Unix the limitation is logged.
    pub fn kill_process_group(&self) {
        #[cfg(unix)]
        let _ = self.try_kill_process_group();
        #[cfg(not(unix))]
        if let Err(error) = self.try_kill_process_group() {
            tracing::warn!(%error, "process-group termination is unsupported on this platform");
        }
    }

    /// SIGKILLs the launch's whole process group; the child leads it (`process_group(0)`).
    #[cfg(unix)]
    pub fn try_kill_process_group(&self) -> Result<(), ContainmentError> {
        let Some(pgid) = self
            .child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(rustix::process::Pid::from_raw)
        else {
            return Ok(());
        };
        match rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(ContainmentError::Io(error.into())),
        }
    }

    /// Terminates only the direct child through its owned handle and reports that descendants survive.
    #[cfg(windows)]
    #[allow(unsafe_code)]
    pub fn try_kill_process_group(&self) -> Result<(), ContainmentError> {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
        if let Some(handle) = self.child.raw_handle() {
            // SAFETY: `handle` is the live process handle tokio owns for this child; neither call closes it.
            if unsafe { TerminateProcess(handle as _, WINDOWS_TERMINATE_EXIT_CODE) } == 0 {
                let error = std::io::Error::last_os_error();
                // SAFETY: as above; a zero timeout only polls whether the process has already exited.
                if unsafe { WaitForSingleObject(handle as _, 0) } != WAIT_OBJECT_0 {
                    return Err(ContainmentError::Io(error));
                }
            }
        }
        Err(windows_group_kill_unsupported())
    }

    #[cfg(not(any(unix, windows)))]
    pub fn try_kill_process_group(&self) -> Result<(), ContainmentError> {
        Err(ContainmentError::ContainmentUnavailable {
            reason: "process-group termination is unsupported on this platform".into(),
        })
    }
}

#[cfg(any(windows, test))]
fn windows_group_kill_unsupported() -> ContainmentError {
    ContainmentError::ContainmentUnavailable {
        reason: "process-group termination is unsupported on Windows without a Job Object; terminated direct child process only".into(),
    }
}

/// Exit code `TerminateProcess` gives the direct child when a Job Object is unavailable.
#[cfg(windows)]
const WINDOWS_TERMINATE_EXIT_CODE: u32 = 1;

/// A spawned launch the program has not exec'd in yet; dropping it unreleased kills and reaps the launch.
pub struct PendingLaunch {
    launched: Option<ContainedChild>,
    handshake: Option<Handshake>,
}

/// The trampoline signals `R` on its status socket, then execs only after reading the launcher's ack from it.
struct Handshake {
    status: LaunchStatus,
    ack: Ack,
}

/// The launcher's end of the status socket; dropping it unacked shuts the write side, so the trampoline exits.
#[cfg(unix)]
struct Ack(std::os::unix::net::UnixStream);

#[cfg(not(unix))]
struct Ack(());

#[cfg(unix)]
impl Ack {
    fn release(&self) -> Result<(), ContainmentError> {
        use std::io::Write;
        (&self.0)
            .write_all(b"A\n")
            .map_err(|error| ContainmentError::LaunchRefused {
                reason: format!("worker exited before its release: {error}"),
            })
    }
}

#[cfg(not(unix))]
impl Ack {
    fn release(&self) -> Result<(), ContainmentError> {
        Err(ContainmentError::ContainmentUnavailable {
            reason: "Unix status socket handshake is unsupported on this platform".into(),
        })
    }
}

#[cfg(unix)]
impl Drop for Ack {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Write);
    }
}

impl PendingLaunch {
    fn launched(&self) -> &ContainedChild {
        self.launched
            .as_ref()
            .expect("a pending launch holds its child until consumed")
    }

    fn take(mut self) -> ContainedChild {
        self.handshake = None;
        self.launched
            .take()
            .expect("a pending launch holds its child until consumed")
    }

    pub fn child(&self) -> &Child {
        &self.launched().child
    }

    pub fn mode(&self) -> ContainmentMode {
        self.launched().mode
    }

    /// Closes the ack so the program can never exec; the caller owns killing and reaping the child.
    pub fn into_child(self) -> Child {
        self.take().child
    }

    /// Blocks until the sandbox is ready, then releases the program.
    pub fn ready(mut self) -> Result<ContainedChild, ContainmentError> {
        let Some(handshake) = self.handshake.take() else {
            return Ok(self.take());
        };
        handshake.status.await_ready(LAUNCH_READY_TIMEOUT)?;
        handshake.ack.release()?;
        Ok(self.take())
    }

    /// [`PendingLaunch::ready`] without blocking the runtime; cancelling it kills and reaps the launch.
    pub async fn ready_async(mut self) -> Result<ContainedChild, ContainmentError> {
        let Some(Handshake { status, ack }) = self.handshake.take() else {
            return Ok(self.take());
        };
        let waited = tokio::task::spawn_blocking(move || status.await_ready(LAUNCH_READY_TIMEOUT))
            .await
            .map_err(|error| ContainmentError::LaunchRefused {
                reason: format!("readiness wait failed: {error}"),
            })?;
        waited?;
        ack.release()?;
        Ok(self.take())
    }
}

impl Drop for PendingLaunch {
    fn drop(&mut self) {
        self.handshake = None;
        if let Some(launched) = self.launched.take() {
            kill_and_reap(launched.child);
        }
    }
}

/// A launch with no readiness protocol of its own.
impl From<ContainedChild> for PendingLaunch {
    fn from(launched: ContainedChild) -> Self {
        Self {
            launched: Some(launched),
            handshake: None,
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    if let Some(pgid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
    }
}

/// Seals a bearer into a CLOEXEC memfd (offset 0) for [`WorkerSandboxSpec::with_agent_token_fd`].
#[cfg(target_os = "linux")]
pub fn seal_agent_token(token: &str) -> Result<OwnedHandle, ContainmentError> {
    use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
    use std::io::{Seek, SeekFrom, Write};
    if token.is_empty() || token.contains(['\n', '\r', '\0']) {
        return Err(ContainmentError::InvalidSpec(
            "agent token must be non-empty and single-line".into(),
        ));
    }
    let fd = memfd_create(
        "akort-agent-token",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .map_err(std::io::Error::from)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.seek(SeekFrom::Start(0))?;
    let fd = OwnedHandle::from(file);
    fcntl_add_seals(
        &fd,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .map_err(std::io::Error::from)?;
    Ok(fd)
}

#[cfg(not(target_os = "linux"))]
pub fn seal_agent_token(_token: &str) -> Result<OwnedHandle, ContainmentError> {
    Err(ContainmentError::ContainmentUnavailable {
        reason: "sealed token fds require Linux memfd".into(),
    })
}

/// A fresh read-only open file description at offset 0, so repeated launches never share a read offset.
#[cfg(target_os = "linux")]
fn reopen_token_fd(fd: &OwnedHandle) -> Result<OwnedHandle, ContainmentError> {
    use std::os::fd::AsRawFd;
    let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|error| ContainmentError::Io(error.into()))
}

#[cfg(target_os = "linux")]
fn launch_token_fd(spec: &WorkerSandboxSpec) -> Result<Option<OwnedHandle>, ContainmentError> {
    match (&spec.agent_bearer_token, &spec.agent_token_fd) {
        (Some(_), Some(_)) => Err(ContainmentError::InvalidSpec(
            "agent_bearer_token and agent_token_fd are mutually exclusive".into(),
        )),
        (Some(token), None) => seal_agent_token(token).map(Some),
        (None, Some(fd)) => reopen_token_fd(fd).map(Some),
        (None, None) => Ok(None),
    }
}

/// Bearer for the explicit uncontained override, delivered through the direct child env.
fn uncontained_token(
    spec: &WorkerSandboxSpec,
) -> Result<Option<Zeroizing<String>>, ContainmentError> {
    match (&spec.agent_bearer_token, &spec.agent_token_fd) {
        (Some(_), Some(_)) => Err(ContainmentError::InvalidSpec(
            "agent_bearer_token and agent_token_fd are mutually exclusive".into(),
        )),
        (Some(token), None) => Ok(Some(token.clone())),
        (None, Some(fd)) => token_from_fd(fd).map(Some),
        (None, None) => Ok(None),
    }
}

#[cfg(target_os = "linux")]
fn token_from_fd(fd: &OwnedHandle) -> Result<Zeroizing<String>, ContainmentError> {
    read_token_secret(reopen_token_fd(fd)?)
}

#[cfg(not(target_os = "linux"))]
fn token_from_fd(_fd: &OwnedHandle) -> Result<Zeroizing<String>, ContainmentError> {
    Err(ContainmentError::ContainmentUnavailable {
        reason: "sealed token fds are Linux-only; pass agent_bearer_token for local-trust launches"
            .into(),
    })
}

#[cfg(target_os = "linux")]
fn read_token_secret(fd: OwnedHandle) -> Result<Zeroizing<String>, ContainmentError> {
    use std::io::Read;
    let mut raw = Zeroizing::new(String::new());
    std::fs::File::from(fd).read_to_string(&mut raw)?;
    let token = raw.trim_end_matches('\n');
    if token.is_empty() {
        return Err(ContainmentError::LaunchRefused {
            reason: "agent token fd is empty".into(),
        });
    }
    Ok(Zeroizing::new(token.to_owned()))
}

pub fn agent_socket_dir(state_dir: &Path, agent_id: &str) -> Result<PathBuf, ContainmentError> {
    validate_agent_id(agent_id)?;
    Ok(state_dir.join("agent-sockets").join(agent_id))
}

pub fn ensure_agent_socket_dir(
    state_dir: &Path,
    agent_id: &str,
) -> Result<PathBuf, ContainmentError> {
    let sockets_root = state_dir.join("agent-sockets");
    let dir = agent_socket_dir(state_dir, agent_id)?;
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sockets_root, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = sockets_root;
    Ok(dir)
}

pub fn agent_home_dir(state_dir: &Path, agent_id: &str) -> Result<PathBuf, ContainmentError> {
    validate_agent_id(agent_id)?;
    Ok(state_dir.join(AGENT_HOME_ROOT).join(agent_id))
}

/// Creates `$STATE_DIR/agent-home/<agent_id>` (0700, no symlinks) and returns it for `with_rw_path`.
pub fn ensure_agent_home_dir(
    state_dir: &Path,
    agent_id: &str,
) -> Result<PathBuf, ContainmentError> {
    validate_agent_id(agent_id)?;
    let state_dir = std::fs::canonicalize(state_dir)?;
    let components = [OsStr::new(AGENT_HOME_ROOT), OsStr::new(agent_id)];
    open_private_dir_chain(&state_dir, &components, DirChainMode::CreatePrivate)?;
    agent_home_dir(&state_dir, agent_id)
}

fn validate_agent_id(agent_id: &str) -> Result<(), ContainmentError> {
    if agent_id.is_empty()
        || agent_id.contains(['/', '\\', '\0'])
        || agent_id == "."
        || agent_id == ".."
    {
        return Err(ContainmentError::InvalidSpec(format!(
            "invalid agent_id {agent_id:?}"
        )));
    }
    let mut components = Path::new(agent_id).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(ContainmentError::InvalidSpec(format!(
            "agent_id must be a single path component: {agent_id:?}"
        ))),
    }
}

fn rejects_host_secret_exposure(path: &Path, label: &str) -> Result<(), ContainmentError> {
    if path == Path::new("/")
        || path == Path::new("/etc")
        || path == Path::new("/etc/resolv.conf")
        || path == Path::new("/proc")
        || path.starts_with("/proc/")
        || path == Path::new("/dev")
    {
        return Err(ContainmentError::InvalidSpec(format!(
            "{label} may not expose {}",
            path.display()
        )));
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str())
        && FORBIDDEN_HOST_FILES.contains(&name)
    {
        return Err(ContainmentError::InvalidSpec(format!(
            "{label} may not expose host daemon file {name}"
        )));
    }
    if path.is_dir() {
        for forbidden in FORBIDDEN_HOST_FILES {
            if path.join(forbidden).exists() {
                return Err(ContainmentError::InvalidSpec(format!(
                    "{label} ({}) must not expose host state dir containing {forbidden}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn daemon_state_dir_of(
    agent_socket_dir: &Path,
    agent_id: &str,
) -> Result<PathBuf, ContainmentError> {
    let layout_error = || {
        ContainmentError::InvalidSpec(format!(
            "agent_socket_dir {} must be $STATE_DIR/agent-sockets/{agent_id}",
            agent_socket_dir.display()
        ))
    };
    if agent_socket_dir.file_name() != Some(OsStr::new(agent_id)) {
        return Err(layout_error());
    }
    let sockets_root = agent_socket_dir.parent().ok_or_else(layout_error)?;
    if sockets_root.file_name() != Some(OsStr::new("agent-sockets")) {
        return Err(layout_error());
    }
    sockets_root
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(layout_error)
}

#[cfg(target_os = "linux")]
fn reject_state_dir_overlap(
    mount_canon: &Path,
    state_dir_canon: &Path,
    label: &str,
) -> Result<(), ContainmentError> {
    if mount_canon.starts_with(state_dir_canon) || state_dir_canon.starts_with(mount_canon) {
        return Err(ContainmentError::InvalidSpec(format!(
            "{label} ({}) overlaps daemon state dir ({})",
            mount_canon.display(),
            state_dir_canon.display()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::enum_variant_names,
    reason = "each mode names the private-dir policy it enforces"
)]
#[doc(hidden)]
pub enum DirChainMode {
    /// Creates missing levels 0700 and forces every level to 0700.
    CreatePrivate,
    /// Refuses a group- or world-writable level.
    VerifyPrivate,
    /// Creates missing levels 0700, tightens a level with any group/other bit, and refuses one that stays open.
    CreateStrictPrivate,
    /// Refuses a level with any group/other bit.
    VerifyStrictPrivate,
}

impl DirChainMode {
    #[cfg_attr(not(unix), allow(dead_code))]
    fn creates(self) -> bool {
        matches!(self, Self::CreatePrivate | Self::CreateStrictPrivate)
    }
}

/// What a walk proved: `identities[0]` is the base's `(st_dev, st_ino)`, then one per component.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct PrivateDirChain {
    pub identities: Vec<(u64, u64)>,
    /// Whether this walk's `mkdirat` created the last component.
    pub created_leaf: bool,
}

/// A walked level the chain refuses; callers that predate it surface it as `InvalidSpec`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct UnsafeDir {
    pub path: PathBuf,
    pub reason: &'static str,
}

impl From<UnsafeDir> for ContainmentError {
    fn from(unsafe_dir: UnsafeDir) -> Self {
        ContainmentError::InvalidSpec(format!(
            "rw_path component {}: {}",
            unsafe_dir.path.display(),
            unsafe_dir.reason
        ))
    }
}

/// Either an I/O failure walking the chain or a level that fails its mode's checks.
#[derive(Debug)]
#[doc(hidden)]
pub enum DirChainError {
    #[cfg_attr(not(unix), allow(dead_code))]
    Io(std::io::Error),
    Unsafe(UnsafeDir),
}

impl From<DirChainError> for ContainmentError {
    fn from(error: DirChainError) -> Self {
        match error {
            DirChainError::Io(error) => ContainmentError::Io(error),
            DirChainError::Unsafe(unsafe_dir) => unsafe_dir.into(),
        }
    }
}

#[doc(hidden)]
pub fn open_private_dir_chain(
    base: &Path,
    components: &[&OsStr],
    mode: DirChainMode,
) -> Result<PrivateDirChain, ContainmentError> {
    #[cfg(unix)]
    let uid = rustix::process::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 0;
    open_private_dir_chain_for_uid(base, components, mode, uid)
}

pub(crate) fn open_private_dir_chain_for_uid(
    base: &Path,
    components: &[&OsStr],
    mode: DirChainMode,
    expected_uid: u32,
) -> Result<PrivateDirChain, ContainmentError> {
    walk_private_dir_chain(base, components, mode, expected_uid).map_err(Into::into)
}

/// The walk itself, keeping the refusal reason structured for callers that report it in their own errors.
#[cfg(unix)]
#[doc(hidden)]
pub fn walk_private_dir_chain(
    base: &Path,
    components: &[&OsStr],
    mode: DirChainMode,
    expected_uid: u32,
) -> Result<PrivateDirChain, DirChainError> {
    use rustix::fs::{CWD, Mode, OFlags, fchmod, fstat, mkdirat, openat};
    let io = |error: rustix::io::Errno| DirChainError::Io(error.into());
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let private = Mode::from_raw_mode(0o700);
    let mut fd = openat(CWD, base, dir_flags, Mode::empty()).map_err(io)?;
    let root = fstat(&fd).map_err(io)?;
    let mut chain = PrivateDirChain {
        identities: vec![(root.st_dev as u64, root.st_ino as u64)],
        created_leaf: false,
    };
    let mut current = base.to_path_buf();
    for component in components {
        current.push(component);
        let refuse = |reason| {
            DirChainError::Unsafe(UnsafeDir {
                path: current.clone(),
                reason,
            })
        };
        if mode.creates() {
            chain.created_leaf = match mkdirat(&fd, *component, private) {
                Ok(()) => true,
                Err(rustix::io::Errno::EXIST) => false,
                Err(error) => return Err(io(error)),
            };
        }
        // O_NOFOLLOW refuses a symlinked component before anything is created or chmodded under it.
        fd = openat(&fd, *component, dir_flags | OFlags::NOFOLLOW, Mode::empty())
            .map_err(|_| refuse("is missing, a symlink, or not a directory"))?;
        let mut stat = fstat(&fd).map_err(io)?;
        if stat.st_uid != expected_uid {
            return Err(refuse("is not owned by the expected uid"));
        }
        match mode {
            DirChainMode::CreatePrivate => fchmod(&fd, private).map_err(io)?,
            DirChainMode::VerifyPrivate if stat.st_mode & 0o022 != 0 => {
                return Err(refuse("is group/world writable"));
            }
            DirChainMode::CreateStrictPrivate if stat.st_mode & 0o077 != 0 => {
                fchmod(&fd, private).map_err(io)?;
                stat = fstat(&fd).map_err(io)?;
            }
            _ => {}
        }
        let strict = matches!(
            mode,
            DirChainMode::CreateStrictPrivate | DirChainMode::VerifyStrictPrivate
        );
        if strict && stat.st_mode & 0o077 != 0 {
            return Err(refuse("is not private (0700)"));
        }
        chain
            .identities
            .push((stat.st_dev as u64, stat.st_ino as u64));
    }
    Ok(chain)
}

#[cfg(not(unix))]
#[doc(hidden)]
pub fn walk_private_dir_chain(
    base: &Path,
    _components: &[&OsStr],
    _mode: DirChainMode,
    _expected_uid: u32,
) -> Result<PrivateDirChain, DirChainError> {
    Err(DirChainError::Unsafe(UnsafeDir {
        path: base.to_path_buf(),
        reason: "cannot be verified as private on this platform",
    }))
}

/// A writable mount is inside the agent's own home, or is exactly one isolated account home `$STATE_DIR/accounts/<provider>/<account_id>`.
fn validate_rw_path(
    raw: &Path,
    state_dir: &Path,
    agent_id: &str,
) -> Result<PathBuf, ContainmentError> {
    let agent_home = agent_home_dir(state_dir, agent_id)?;
    let outside = || {
        ContainmentError::InvalidSpec(format!(
            "rw_path {} must be inside {} or be exactly {}/accounts/<provider>/<account_id>",
            raw.display(),
            agent_home.display(),
            state_dir.display()
        ))
    };
    let rest = raw.strip_prefix(state_dir).map_err(|_| outside())?;
    let components: Vec<&OsStr> = rest
        .components()
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err(()),
        })
        .collect::<Result<_, _>>()
        .map_err(|()| {
            ContainmentError::InvalidSpec(format!(
                "rw_path {} must be a normalized path",
                raw.display()
            ))
        })?;
    let mode = if raw.starts_with(&agent_home) {
        DirChainMode::VerifyPrivate
    } else if is_account_home(&components) {
        DirChainMode::VerifyStrictPrivate
    } else {
        return Err(outside());
    };
    open_private_dir_chain(state_dir, &components, mode)?;
    Ok(raw.to_path_buf())
}

/// `["accounts", provider, account_id]` with a known provider and a plain single-component account id.
fn is_account_home(components: &[&OsStr]) -> bool {
    let [root, provider, account_id] = components else {
        return false;
    };
    let plain = |name: &OsStr| {
        name.to_str().is_some_and(|name| {
            !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
        })
    };
    *root == OsStr::new("accounts")
        && provider
            .to_str()
            .is_some_and(|provider| akort_proto::ACCOUNT_PROVIDERS.contains(&provider))
        && plain(account_id)
}

fn validate_ro_state_file(raw: &Path, state_dir: &Path) -> Result<PathBuf, ContainmentError> {
    if raw
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} must not contain parent traversal",
            raw.display()
        )));
    }
    let launch_context_dir = state_dir.join(crate::harness::workspace::LAUNCH_CONTEXT_DIR);
    let dir_meta = std::fs::symlink_metadata(&launch_context_dir).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files launch context dir {} is inaccessible: {error}",
            launch_context_dir.display()
        ))
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(ContainmentError::InvalidSpec(format!(
            "ro_state_files launch context dir {} must be a real directory",
            launch_context_dir.display()
        )));
    }
    let launch_context_canon = std::fs::canonicalize(&launch_context_dir).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files launch context dir {} is invalid: {error}",
            launch_context_dir.display()
        ))
    })?;
    if launch_context_canon != launch_context_dir {
        return Err(ContainmentError::InvalidSpec(format!(
            "ro_state_files launch context dir {} is not canonical",
            launch_context_dir.display()
        )));
    }
    let parent = raw.parent().ok_or_else(|| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} has no parent directory",
            raw.display()
        ))
    })?;
    let parent_canon = std::fs::canonicalize(parent).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files parent {} is not accessible: {error}",
            parent.display()
        ))
    })?;
    if parent_canon != launch_context_canon {
        return Err(ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} must reside directly inside {}",
            raw.display(),
            launch_context_canon.display()
        )));
    }
    let file_name = raw.file_name().ok_or_else(|| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} missing file name",
            raw.display()
        ))
    })?;
    let candidate = launch_context_canon.join(file_name);
    let raw_meta = std::fs::symlink_metadata(raw).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} is not accessible: {error}",
            raw.display()
        ))
    })?;
    let meta = std::fs::symlink_metadata(&candidate).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} is not accessible: {error}",
            candidate.display()
        ))
    })?;
    if raw_meta.file_type().is_symlink()
        || !raw_meta.file_type().is_file()
        || meta.file_type().is_symlink()
        || !meta.file_type().is_file()
    {
        return Err(ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} must be an existing regular file, not a symlink or directory",
            candidate.display()
        )));
    }
    let canon = std::fs::canonicalize(&candidate).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} is invalid: {error}",
            candidate.display()
        ))
    })?;
    if canon != candidate || canon.parent() != Some(launch_context_canon.as_path()) {
        return Err(ContainmentError::InvalidSpec(format!(
            "ro_state_files entry {} is not canonical inside {}",
            raw.display(),
            launch_context_canon.display()
        )));
    }
    rejects_host_secret_exposure(&canon, "ro_state_files")?;
    Ok(canon)
}

fn verify_agent_socket(
    child: &Path,
    dir_canon: &Path,
    label: &str,
) -> Result<PathBuf, ContainmentError> {
    let parent = child
        .parent()
        .ok_or_else(|| ContainmentError::InvalidSpec(format!("{label} has no parent directory")))?;
    let parent_canon = std::fs::canonicalize(parent).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "{label} parent {} is not accessible: {error}",
            parent.display()
        ))
    })?;
    if parent_canon != dir_canon {
        return Err(ContainmentError::InvalidSpec(format!(
            "{label} ({}) must reside directly inside agent_socket_dir ({})",
            child.display(),
            dir_canon.display()
        )));
    }
    let file_name = child
        .file_name()
        .ok_or_else(|| ContainmentError::InvalidSpec(format!("{label} missing file name")))?;
    let socket = parent_canon.join(file_name);
    if !is_unix_socket(&socket) {
        return Err(ContainmentError::InvalidSpec(format!(
            "{label} ({}) must be an existing Unix socket, not a symlink or other file",
            socket.display()
        )));
    }
    Ok(socket)
}

#[cfg(unix)]
fn is_unix_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(not(unix))]
fn is_unix_socket(_path: &Path) -> bool {
    false
}

struct ValidatedPaths {
    worktree: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ro_paths: Vec<PathBuf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ro_state_files: Vec<PathBuf>,
    /// Shared writable dirs, bound before the read-only paths.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    allowed_rw_paths: Vec<PathBuf>,
    /// Agent-home writable dirs inside the state dir, bound after the worktree.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    rw_paths: Vec<PathBuf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    agent_socket_dir: PathBuf,
    mcp_sock_path: Option<PathBuf>,
    egress_sock_path: Option<PathBuf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    forwarder_bridge: Option<PathBuf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    state_dir: PathBuf,
}

fn validate_spec(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
) -> Result<ValidatedPaths, ContainmentError> {
    validate_agent_id(&spec.agent_id)?;
    let worktree = std::fs::canonicalize(&spec.worktree_path).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "worktree_path {} is invalid: {error}",
            spec.worktree_path.display()
        ))
    })?;
    if !worktree.is_dir() {
        return Err(ContainmentError::InvalidSpec(format!(
            "worktree_path {} is not a directory",
            worktree.display()
        )));
    }
    rejects_host_secret_exposure(&worktree, "worktree_path")?;

    let agent_socket_dir = std::fs::canonicalize(&spec.agent_socket_dir).map_err(|error| {
        ContainmentError::InvalidSpec(format!(
            "agent_socket_dir {} is invalid: {error}",
            spec.agent_socket_dir.display()
        ))
    })?;
    if !agent_socket_dir.is_dir() {
        return Err(ContainmentError::InvalidSpec(format!(
            "agent_socket_dir {} is not a directory",
            agent_socket_dir.display()
        )));
    }
    let state_dir = daemon_state_dir_of(&agent_socket_dir, &spec.agent_id)?;

    let mcp_sock_path = match &spec.mcp_sock_path {
        Some(path) => Some(verify_agent_socket(
            path,
            &agent_socket_dir,
            "mcp_sock_path",
        )?),
        None => None,
    };
    let egress_sock_path = match &spec.network_mode {
        NetworkMode::Offline => None,
        NetworkMode::EgressProxy { egress_sock_path } => Some(verify_agent_socket(
            egress_sock_path,
            &agent_socket_dir,
            "egress_sock_path",
        )?),
    };

    if spec.extra_env.contains_key(ENV_AGENT_TOKEN) {
        return Err(ContainmentError::InvalidSpec(format!(
            "{ENV_AGENT_TOKEN} must be passed as a sealed token fd, not env"
        )));
    }
    if spec.inherited_fds.len() > 1 {
        return Err(ContainmentError::InvalidSpec(format!(
            "at most one inherited fd fits slot {INHERITED_CHILD_FD}"
        )));
    }
    let forwarder_bridge = match (&spec.egress_forwarder, &egress_sock_path) {
        (None, _) => None,
        (Some(_), None) => {
            return Err(ContainmentError::InvalidSpec(
                "egress_forwarder requires NetworkMode::EgressProxy".into(),
            ));
        }
        (Some(bridge), Some(_)) => {
            let canon = std::fs::canonicalize(bridge).map_err(|error| {
                ContainmentError::InvalidSpec(format!(
                    "egress_forwarder {} is invalid: {error}",
                    bridge.display()
                ))
            })?;
            if !canon.is_file() {
                return Err(ContainmentError::InvalidSpec(format!(
                    "egress_forwarder {} is not a file",
                    canon.display()
                )));
            }
            rejects_host_secret_exposure(&canon, "egress_forwarder")?;
            Some(canon)
        }
    };

    let ro_paths = canonical_mount_paths(
        policy
            .extra_ro_paths
            .iter()
            .chain(spec.allowed_ro_paths.iter()),
        "allowed_ro_paths",
    )?;
    let allowed_rw_paths = canonical_mount_paths(spec.allowed_rw_paths.iter(), "allowed_rw_paths")?;

    let mut ro_state_files = Vec::new();
    for raw in &spec.ro_state_files {
        let path = validate_ro_state_file(raw, &state_dir)?;
        if !ro_state_files.contains(&path) {
            ro_state_files.push(path);
        }
    }

    let mut rw_paths = Vec::new();
    for raw in &spec.rw_paths {
        let path = validate_rw_path(raw, &state_dir, &spec.agent_id)?;
        if !rw_paths.contains(&path) {
            rw_paths.push(path);
        }
    }

    Ok(ValidatedPaths {
        worktree,
        ro_paths,
        ro_state_files,
        allowed_rw_paths,
        rw_paths,
        agent_socket_dir,
        mcp_sock_path,
        egress_sock_path,
        forwarder_bridge,
        state_dir,
    })
}

fn canonical_mount_paths<'a>(
    raw_paths: impl Iterator<Item = &'a PathBuf>,
    label: &str,
) -> Result<Vec<PathBuf>, ContainmentError> {
    let mut paths = Vec::new();
    for raw in raw_paths {
        rejects_host_secret_exposure(raw, label)?;
        let canon = std::fs::canonicalize(raw).map_err(|error| {
            ContainmentError::InvalidSpec(format!(
                "{label} entry {} is invalid: {error}",
                raw.display()
            ))
        })?;
        rejects_host_secret_exposure(&canon, label)?;
        if !paths.contains(&canon) {
            paths.push(canon);
        }
    }
    Ok(paths)
}

fn collect_sandbox_env(
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for key in &spec.env_allowlist {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.clone(), value);
        }
    }
    env.entry("PATH".to_owned())
        .or_insert_with(|| "/usr/local/bin:/usr/bin:/bin".to_owned());
    env.entry("HOME".to_owned())
        .or_insert_with(|| "/tmp".to_owned());
    for (key, value) in &spec.extra_env {
        env.insert(key.clone(), value.clone());
    }
    env.insert(ENV_AGENT_ID.to_owned(), spec.agent_id.clone());
    env.insert(
        ENV_WORKTREE.to_owned(),
        paths.worktree.to_string_lossy().into_owned(),
    );
    if let Some(mcp_sock) = &paths.mcp_sock_path {
        env.insert(
            ENV_MCP_SOCK.to_owned(),
            mcp_sock.to_string_lossy().into_owned(),
        );
    }
    if let Some(egress_sock) = &paths.egress_sock_path {
        env.insert(
            ENV_EGRESS_SOCK.to_owned(),
            egress_sock.to_string_lossy().into_owned(),
        );
        env.entry("NO_PROXY".to_owned()).or_default();
    }
    // The bearer never enters this map: bwrap `--setenv` would put it in argv.
    env.remove(ENV_AGENT_TOKEN);
    env
}

#[cfg(target_os = "linux")]
struct TrampolinePlan<'a> {
    inherited: bool,
    max_rss_bytes: Option<u64>,
    token: bool,
    forwarder: Option<(&'a Path, &'a Path)>,
}

#[cfg(target_os = "linux")]
fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Order matters: token read (fail closed) -> fd sweep -> forwarder ready -> ready byte -> launcher ack -> exec.
/// The sweep names single-digit fds only: [`mark_inherited_fds_cloexec`] keeps every higher one from reaching it.
#[cfg(target_os = "linux")]
fn build_fd_close_trampoline(plan: &TrampolinePlan<'_>) -> String {
    let mut keep = format!("0|1|2|{STATUS_CHILD_FD}");
    if plan.forwarder.is_some() {
        keep.push_str(&format!(
            "|{FORWARDER_READY_READ_CHILD_FD}|{FORWARDER_READY_WRITE_CHILD_FD}"
        ));
    }
    if plan.inherited {
        keep.push_str(&format!("|{INHERITED_CHILD_FD}"));
    }
    let mut script = String::new();
    if plan.token {
        script.push_str(&format!(
            "IFS= read -r {ENV_AGENT_TOKEN} <&{TOKEN_CHILD_FD} && [ -n \"${ENV_AGENT_TOKEN}\" ] || exit 97; exec {TOKEN_CHILD_FD}<&-; "
        ));
    }
    script.push_str(&format!(
        "for f in /proc/self/fd/*; do fd=${{f##*/}}; case \"$fd\" in {keep}) ;; [3-9]) eval \"exec ${{fd}}<&-\" 2>/dev/null || true ;; esac; done;"
    ));
    if let Some(bytes) = plan.max_rss_bytes {
        let kib = bytes.div_ceil(1024).max(1);
        script.push_str(&format!(
            " prlimit --rss={bytes} --pid=$$ 2>/dev/null || ulimit -m {kib} 2>/dev/null || true;"
        ));
    }
    if let Some((bridge, sock)) = plan.forwarder {
        let port = EGRESS_FORWARDER_PORT;
        let (ready_read, ready_write) = (
            FORWARDER_READY_READ_CHILD_FD,
            FORWARDER_READY_WRITE_CHILD_FD,
        );
        let proxy = format!("http://127.0.0.1:{port}");
        // The forwarder sees neither the (still unexported) bearer nor any worker-allowlisted fd.
        let mut closed = format!("{STATUS_CHILD_FD}>&- {ready_read}>&-");
        if plan.inherited {
            closed.push_str(&format!(" {INHERITED_CHILD_FD}>&-"));
        }
        script.push_str(&format!(
            " {bridge} egress 127.0.0.1:{port} {sock} --ready-fd {ready_write} >/dev/null {closed} & exec {ready_write}>&-; [ \"$(head -c 1 <&{ready_read})\" = R ] || exit 98; exec {ready_read}<&-; export HTTPS_PROXY={proxy} HTTP_PROXY={proxy} https_proxy={proxy} http_proxy={proxy};",
            bridge = sh_quote(bridge),
            sock = sh_quote(sock),
        ));
    }
    if plan.token {
        script.push_str(&format!(" export {ENV_AGENT_TOKEN};"));
    }
    script.push_str(&format!(
        " printf R >&{STATUS_CHILD_FD} || exit 99; IFS= read -r akort_ack <&{STATUS_CHILD_FD} && [ \"$akort_ack\" = A ] || exit 95; exec {STATUS_CHILD_FD}>&-; exec \"$@\""
    ));
    script
}

#[cfg(target_os = "linux")]
fn push_bpf_insn(out: &mut Vec<u8>, code: u16, jt: u8, jf: u8, k: u32) {
    out.extend_from_slice(&code.to_ne_bytes());
    out.push(jt);
    out.push(jf);
    out.extend_from_slice(&k.to_ne_bytes());
}

#[cfg(target_os = "linux")]
struct SeccompArch {
    audit_arch: u32,
    ioctl: u32,
    ptrace: u32,
    process_vm_readv: u32,
    process_vm_writev: u32,
    io_uring_setup: u32,
    io_uring_enter: u32,
    io_uring_register: u32,
}

#[cfg(target_os = "linux")]
fn build_seccomp_bpf() -> Option<Vec<u8>> {
    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const EPERM: u32 = 1;
    const TIOCSTI: u32 = 0x5412;

    #[cfg(target_arch = "x86_64")]
    const ARCH: Option<SeccompArch> = Some(SeccompArch {
        audit_arch: 0xC000_003E,
        ioctl: 16,
        ptrace: 101,
        process_vm_readv: 310,
        process_vm_writev: 311,
        io_uring_setup: 425,
        io_uring_enter: 426,
        io_uring_register: 427,
    });
    #[cfg(target_arch = "aarch64")]
    const ARCH: Option<SeccompArch> = Some(SeccompArch {
        audit_arch: 0xC000_00B7,
        ioctl: 29,
        ptrace: 117,
        process_vm_readv: 270,
        process_vm_writev: 271,
        io_uring_setup: 425,
        io_uring_enter: 426,
        io_uring_register: 427,
    });
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const ARCH: Option<SeccompArch> = None;

    let arch = ARCH?;

    #[cfg(target_endian = "little")]
    const ARG1_LOW_OFFSET: u32 = 24;
    #[cfg(target_endian = "big")]
    const ARG1_LOW_OFFSET: u32 = 28;

    let mut bpf = Vec::with_capacity(14 * 8);
    push_bpf_insn(&mut bpf, BPF_LD | BPF_W | BPF_ABS, 0, 0, 4);
    push_bpf_insn(&mut bpf, BPF_JMP | BPF_JEQ | BPF_K, 0, 11, arch.audit_arch);
    push_bpf_insn(&mut bpf, BPF_LD | BPF_W | BPF_ABS, 0, 0, 0);
    push_bpf_insn(&mut bpf, BPF_JMP | BPF_JEQ | BPF_K, 9, 0, arch.ptrace);
    push_bpf_insn(
        &mut bpf,
        BPF_JMP | BPF_JEQ | BPF_K,
        8,
        0,
        arch.process_vm_readv,
    );
    push_bpf_insn(
        &mut bpf,
        BPF_JMP | BPF_JEQ | BPF_K,
        7,
        0,
        arch.process_vm_writev,
    );
    push_bpf_insn(
        &mut bpf,
        BPF_JMP | BPF_JEQ | BPF_K,
        6,
        0,
        arch.io_uring_setup,
    );
    push_bpf_insn(
        &mut bpf,
        BPF_JMP | BPF_JEQ | BPF_K,
        5,
        0,
        arch.io_uring_enter,
    );
    push_bpf_insn(
        &mut bpf,
        BPF_JMP | BPF_JEQ | BPF_K,
        4,
        0,
        arch.io_uring_register,
    );
    push_bpf_insn(&mut bpf, BPF_JMP | BPF_JEQ | BPF_K, 0, 2, arch.ioctl);
    push_bpf_insn(&mut bpf, BPF_LD | BPF_W | BPF_ABS, 0, 0, ARG1_LOW_OFFSET);
    push_bpf_insn(&mut bpf, BPF_JMP | BPF_JEQ | BPF_K, 1, 0, TIOCSTI);
    push_bpf_insn(&mut bpf, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ALLOW);
    push_bpf_insn(&mut bpf, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ERRNO | EPERM);
    Some(bpf)
}

#[cfg(target_os = "linux")]
fn require_seccomp_program(program: Option<Vec<u8>>) -> Result<Vec<u8>, ContainmentError> {
    program.ok_or_else(|| ContainmentError::ContainmentUnavailable {
        reason: format!(
            "seccomp is required but no filter exists for target arch {}",
            std::env::consts::ARCH
        ),
    })
}

#[cfg(target_os = "linux")]
fn create_seccomp_memfd(
    policy: &ContainmentPolicy,
) -> Result<Option<std::fs::File>, ContainmentError> {
    use std::io::{Seek, SeekFrom, Write};
    if !policy.enable_seccomp {
        return Ok(None);
    }
    let program = require_seccomp_program(build_seccomp_bpf())?;
    let unavailable = |error: std::io::Error| ContainmentError::ContainmentUnavailable {
        reason: format!("failed to prepare seccomp memfd: {error}"),
    };
    // CLOEXEC always: every consumer reaches it through a command-fds mapping into the child's seccomp slot.
    let fd = rustix::fs::memfd_create("akort-seccomp", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|error| unavailable(error.into()))?;
    let mut file = std::fs::File::from(fd);
    file.write_all(&program).map_err(unavailable)?;
    file.seek(SeekFrom::Start(0)).map_err(unavailable)?;
    Ok(Some(file))
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mount {
    RoBind(PathBuf),
    Bind(PathBuf),
    Symlink { target: PathBuf, link: PathBuf },
}

#[cfg(target_os = "linux")]
fn host_path_or_symlink(path: &str) -> Option<Mount> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).ok()?;
        Some(Mount::Symlink {
            target,
            link: path.into(),
        })
    } else {
        Some(Mount::RoBind(path.into()))
    }
}

#[cfg(target_os = "linux")]
const OS_RO_EXEC_ROOTS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/nix/store",
    "/run/current-system/sw",
];

/// Whether the sandbox shows `/opt`, which it must not when `state_dir` overlaps it.
#[cfg(target_os = "linux")]
fn mounts_opt(state_dir: Option<&Path>) -> bool {
    let Ok(opt) = std::fs::canonicalize("/opt") else {
        return false;
    };
    let clear = |state_dir: &Path| {
        let state_dir = std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.into());
        reject_state_dir_overlap(&opt, &state_dir, "/opt").is_ok()
    };
    opt.is_dir() && state_dir.is_none_or(clear)
}

pub fn is_os_ro_mounted(canonical_path: &Path, state_dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        if canonical_path.starts_with("/opt") && mounts_opt(Some(state_dir)) {
            return true;
        }
        OS_RO_EXEC_ROOTS.iter().any(|root| {
            canonical_path.starts_with(root)
                || std::fs::canonicalize(root)
                    .ok()
                    .is_some_and(|canon_root| canonical_path.starts_with(canon_root))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (canonical_path, state_dir);
        false
    }
}

pub fn resolve_contained_executable(
    command: &str,
    workspace_path: &Path,
    env_path: Option<&str>,
) -> Result<PathBuf, ContainmentError> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(ContainmentError::InvalidSpec(
            "contained executable command must be non-empty".into(),
        ));
    }
    let raw = Path::new(trimmed);
    let is_bare = !raw.is_absolute()
        && !trimmed.contains(std::path::MAIN_SEPARATOR)
        && !trimmed.contains('/')
        && matches!(
            (raw.components().next(), raw.components().nth(1)),
            (Some(std::path::Component::Normal(_)), None)
        );
    if !raw.is_absolute() && !is_bare {
        let workspace_canon = std::fs::canonicalize(workspace_path).map_err(|err| {
            ContainmentError::InvalidSpec(format!(
                "contained workspace path {} invalid: {err}",
                workspace_path.display()
            ))
        })?;
        let candidate = workspace_canon.join(raw);
        let canon =
            crate::design::binary::canonical_executable_file(&candidate).map_err(|reason| {
                ContainmentError::InvalidSpec(format!("contained executable invalid: {reason}"))
            })?;
        if !canon.starts_with(&workspace_canon) {
            return Err(ContainmentError::InvalidSpec(format!(
                "workspace-relative contained executable {trimmed:?} escapes workspace {}",
                workspace_canon.display()
            )));
        }
        return Ok(canon);
    }
    if raw.is_absolute() {
        return crate::design::binary::canonical_executable_file(raw).map_err(|reason| {
            ContainmentError::InvalidSpec(format!("contained executable invalid: {reason}"))
        });
    }
    let workspace_canon = std::fs::canonicalize(workspace_path).ok();
    let env_dirs: Vec<PathBuf> = env_path
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|d| !d.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let fallback_dirs = ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .into_iter()
        .map(PathBuf::from);
    for dir in env_dirs.into_iter().chain(fallback_dirs) {
        if dir.is_absolute() {
            if let Ok(canon) = crate::design::binary::canonical_executable_file(&dir.join(raw)) {
                return Ok(canon);
            }
        } else if let Some(ws_canon) = &workspace_canon {
            let candidate = ws_canon.join(&dir).join(raw);
            if let Ok(canon) = crate::design::binary::canonical_executable_file(&candidate)
                && canon.starts_with(ws_canon)
            {
                return Ok(canon);
            }
        }
    }
    Err(ContainmentError::InvalidSpec(format!(
        "contained executable {trimmed:?} not found on PATH or standard OS directories"
    )))
}

#[cfg(target_os = "linux")]
fn os_ro_mounts(state_dir: Option<&Path>) -> Vec<Mount> {
    let mut mounts = vec![Mount::RoBind("/usr".into())];
    mounts.extend(
        ["/bin", "/sbin", "/lib", "/lib64"]
            .into_iter()
            .filter_map(host_path_or_symlink),
    );
    mounts.extend(
        ["/nix/store", "/run/current-system/sw"]
            .into_iter()
            .filter(|entry| Path::new(entry).is_dir())
            .map(|entry| Mount::RoBind(entry.into())),
    );
    if mounts_opt(state_dir) {
        mounts.push(Mount::RoBind("/opt".into()));
    } else if Path::new("/opt").is_dir() {
        tracing::warn!("/opt overlaps the daemon state dir; the sandbox does not show it");
    }
    // Mount only TLS/runtime config from /etc; deliberately omit /etc/resolv.conf.
    mounts.extend(
        [
            "/etc/ca-certificates",
            "/etc/ssl/certs",
            "/etc/ssl/openssl.cnf",
            "/etc/pki",
            "/etc/alternatives",
            "/etc/ld.so.cache",
            "/etc/ld.so.conf",
            "/etc/ld.so.conf.d",
            "/etc/localtime",
        ]
        .into_iter()
        .filter(|entry| Path::new(entry).exists())
        .map(|entry| Mount::RoBind(entry.into())),
    );
    mounts.extend(host_path_or_symlink("/etc/ssl/cert.pem"));
    mounts
}

#[cfg(target_os = "linux")]
fn worker_mounts(
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
) -> Result<Vec<Mount>, ContainmentError> {
    let mut mounts = os_ro_mounts(Some(&paths.state_dir));
    let after_os = mounts.len();
    mounts.extend(paths.allowed_rw_paths.iter().cloned().map(Mount::Bind));
    mounts.extend(paths.ro_paths.iter().cloned().map(Mount::RoBind));
    mounts.extend(paths.ro_state_files.iter().cloned().map(Mount::RoBind));
    mounts.extend(paths.forwarder_bridge.iter().cloned().map(Mount::RoBind));
    mounts.push(Mount::Bind(paths.worktree.clone()));
    mounts.extend(paths.rw_paths.iter().cloned().map(Mount::Bind));
    let socket_grants: Vec<&PathBuf> = match (&paths.mcp_sock_path, &paths.egress_sock_path) {
        // Both sockets granted: RO-bind their shared dir so a daemon restart rebinds new socket inodes cleanly.
        (Some(mcp), Some(egress))
            if mcp.parent() == Some(paths.agent_socket_dir.as_path())
                && egress.parent() == Some(paths.agent_socket_dir.as_path()) =>
        {
            mounts.push(Mount::RoBind(paths.agent_socket_dir.clone()));
            vec![&paths.agent_socket_dir]
        }
        (mcp, egress) => {
            let sockets: Vec<&PathBuf> = [mcp, egress].into_iter().flatten().collect();
            mounts.extend(sockets.iter().map(|socket| Mount::Bind((*socket).clone())));
            sockets
        }
    };
    if let Some(program) = &spec.cli_program {
        let env = collect_sandbox_env(spec, paths);
        let cli = cli_program::cli_mounts(&cli_scope(&mounts, spec, paths, &env), program)?;
        // Below every other bind, so a package folder never hides a worktree inside it.
        mounts.splice(after_os..after_os, cli);
    }
    let state_dir_grants: Vec<&PathBuf> = socket_grants
        .into_iter()
        .chain(paths.rw_paths.iter())
        .chain(paths.ro_state_files.iter())
        .collect();
    validate_mounts(&mounts, &paths.state_dir, &state_dir_grants)?;
    Ok(mounts)
}

#[cfg(target_os = "linux")]
fn cli_scope<'a>(
    planned: &'a [Mount],
    spec: &WorkerSandboxSpec,
    paths: &'a ValidatedPaths,
    env: &'a BTreeMap<String, String>,
) -> cli_program::Scope<'a> {
    let user_homes = [
        std::env::var_os("HOME").map(PathBuf::from),
        spec.extra_env.get("HOME").map(PathBuf::from),
    ];
    cli_program::Scope {
        planned,
        state_dir: &paths.state_dir,
        user_homes: user_homes
            .into_iter()
            .flatten()
            .filter(|home| home.is_absolute())
            .collect(),
        search_path: OsStr::new(env.get("PATH").map_or("", String::as_str)),
    }
}

/// Where `program` is installed when no file it can mean is visible inside `spec`'s sandbox.
pub fn hidden_program(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: &Path,
) -> Result<Option<PathBuf>, ContainmentError> {
    #[cfg(target_os = "linux")]
    {
        let paths = validate_spec(policy, spec)?;
        let mounts = worker_mounts(spec, &paths)?;
        let env = collect_sandbox_env(spec, &paths);
        let scope = cli_scope(&mounts, spec, &paths, &env);
        Ok(cli_program::hidden(&scope, program))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (policy, spec, program);
        Ok(None)
    }
}

#[cfg(target_os = "linux")]
fn validate_mounts(
    mounts: &[Mount],
    state_dir: &Path,
    state_dir_grants: &[&PathBuf],
) -> Result<(), ContainmentError> {
    for mount in mounts {
        let (Mount::RoBind(source) | Mount::Bind(source)) = mount else {
            continue;
        };
        let canon = std::fs::canonicalize(source).map_err(|error| {
            ContainmentError::InvalidSpec(format!(
                "mount source {} is not accessible: {error}",
                source.display()
            ))
        })?;
        if state_dir_grants.iter().any(|granted| **granted == canon) {
            continue;
        }
        reject_state_dir_overlap(&canon, state_dir, "mount source")?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn append_mounts(args: &mut Vec<OsString>, mounts: &[Mount]) {
    for mount in mounts {
        let (flag, source, dest) = match mount {
            Mount::RoBind(path) => ("--ro-bind", path, path),
            Mount::Bind(path) => ("--bind", path, path),
            Mount::Symlink { target, link } => ("--symlink", target, link),
        };
        args.push(flag.into());
        args.push(source.as_os_str().to_owned());
        args.push(dest.as_os_str().to_owned());
    }
}

#[cfg(target_os = "linux")]
pub fn planned_bwrap_mount_args(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
) -> Result<Vec<OsString>, ContainmentError> {
    let paths = validate_spec(policy, spec)?;
    let mounts = worker_mounts(spec, &paths)?;
    let mut args = Vec::new();
    append_mounts(&mut args, &mounts);
    Ok(args)
}

#[cfg(target_os = "linux")]
pub fn probe_containment_available(
    policy: &ContainmentPolicy,
) -> Result<ContainmentProbe, ContainmentError> {
    if !policy.bwrap_binary.is_file() {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: format!(
                "bwrap binary not found at {}",
                policy.bwrap_binary.display()
            ),
        });
    }
    let seccomp_file = create_seccomp_memfd(policy)?;

    let mut args: Vec<OsString> = vec![
        "--unshare-user".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-net".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--clearenv".into(),
    ];
    if policy.disable_userns {
        args.push("--disable-userns".into());
    }
    append_mounts(&mut args, &os_ro_mounts(None));
    if seccomp_file.is_some() {
        args.push("--seccomp".into());
        args.push(SECCOMP_CHILD_FD.to_string().into());
    }
    args.push("--".into());
    args.push("/bin/sh".into());
    args.push("-c".into());
    args.push("true".into());

    let mut probe = std::process::Command::new(&policy.bwrap_binary);
    probe.env_clear().args(&args).stdin(Stdio::null());
    if let Some(file) = seccomp_file {
        probe
            .fd_mappings(vec![FdMapping {
                parent_fd: file.into(),
                child_fd: SECCOMP_CHILD_FD,
            }])
            .map_err(|_| ContainmentError::InvalidSpec("colliding child fd mappings".into()))?;
    }
    let output = probe
        .output()
        .map_err(|error| ContainmentError::ContainmentUnavailable {
            reason: format!(
                "failed to execute {}: {error}",
                policy.bwrap_binary.display()
            ),
        })?;
    drop(probe);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(ContainmentError::ContainmentUnavailable {
            reason: format!("bwrap probe exited with {}: {stderr}", output.status),
        });
    }
    Ok(ContainmentProbe {
        bwrap_binary: policy.bwrap_binary.clone(),
        seccomp_enabled: policy.enable_seccomp,
        disable_userns: policy.disable_userns,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn probe_containment_available(
    _policy: &ContainmentPolicy,
) -> Result<ContainmentProbe, ContainmentError> {
    Err(ContainmentError::ContainmentUnavailable {
        reason: "OS worker containment is currently only implemented for Linux bwrap".into(),
    })
}

/// Runs with a cleared environment before bubblewrap forks anything: joins the scope through the inherited
/// `cgroup.procs` fd, acknowledges with `J` on the status pipe, then execs bubblewrap; no `J`, no credited join.
#[cfg(target_os = "linux")]
fn scope_join_launcher() -> String {
    format!(
        "printf 0 >&{SCOPE_JOIN_CHILD_FD} || exit 96; exec {SCOPE_JOIN_CHILD_FD}>&-; printf J >&{STATUS_CHILD_FD} || exit 96; exec \"$@\""
    )
}

/// The launcher's `cgroup.procs` copy, refusing a [`ScopeJoin`] an earlier launch already used.
#[cfg(target_os = "linux")]
fn scope_join_fd(join: &ScopeJoin) -> Result<OwnedHandle, ContainmentError> {
    if join.outcome().is_some() {
        return Err(ContainmentError::InvalidSpec(
            "a scope join is single-use".into(),
        ));
    }
    Ok(join.procs.try_clone()?)
}

/// The status bytes of one launch: `J` from the scope-join launcher (when set), then `R` from the trampoline.
struct LaunchStatus(std::sync::mpsc::Receiver<std::io::Result<Option<u8>>>);

impl LaunchStatus {
    #[cfg(target_os = "linux")]
    fn watch(status: impl std::io::Read + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut status = status;
            loop {
                let mut byte = [0u8; 1];
                let read = status.read(&mut byte).map(|n| (n == 1).then_some(byte[0]));
                let done = !matches!(read, Ok(Some(_)));
                if tx.send(read).is_err() || done {
                    break;
                }
            }
        });
        Self(rx)
    }

    /// EOF before `J` proves a refusal; silence is ambiguous.
    #[cfg(target_os = "linux")]
    fn await_join(
        &self,
        join: &ScopeJoin,
        timeout: std::time::Duration,
    ) -> Result<(), ContainmentError> {
        let unconfirmed = |reason: String| {
            join.settle(JoinOutcome::Unconfirmed);
            ContainmentError::LaunchRefused { reason }
        };
        match self.0.recv_timeout(timeout) {
            Ok(Ok(Some(b'J'))) => {
                join.settle(JoinOutcome::Joined);
                Ok(())
            }
            Ok(Ok(None)) => {
                join.settle(JoinOutcome::Refused);
                Err(ContainmentError::JoinRefused {
                    reason: "launcher exited before joining the lease scope".into(),
                })
            }
            Ok(Ok(Some(byte))) => Err(unconfirmed(format!("unexpected join byte {byte:#04x}"))),
            Ok(Err(error)) => Err(unconfirmed(format!("join pipe failed: {error}"))),
            Err(_) => Err(unconfirmed(format!(
                "scope join unacknowledged within {}ms",
                timeout.as_millis()
            ))),
        }
    }

    fn await_ready(&self, timeout: std::time::Duration) -> Result<(), ContainmentError> {
        let refused = |reason: String| ContainmentError::LaunchRefused { reason };
        match self.0.recv_timeout(timeout) {
            Ok(Ok(Some(b'R'))) => Ok(()),
            Ok(Ok(None)) => Err(refused("worker exited before signalling readiness".into())),
            Ok(Ok(Some(byte))) => Err(refused(format!("unexpected readiness byte {byte:#04x}"))),
            Ok(Err(error)) => Err(refused(format!("readiness pipe failed: {error}"))),
            Err(_) => Err(refused(format!(
                "worker not ready within {}ms",
                timeout.as_millis()
            ))),
        }
    }
}

/// SIGKILLs a launch that never released its program and reaps it; the child leads its process group.
fn kill_and_reap(mut child: Child) {
    let Some(pid) = child.id() else { return };
    #[cfg(unix)]
    kill_process_group(pid);
    let _ = child.start_kill();
    await_killed_exit(pid);
    let _ = child.try_wait();
}

/// Blocks until our unreaped, SIGKILLed child exits; WNOWAIT leaves the reap to tokio so no pid reuse can race it.
#[cfg(target_os = "linux")]
fn await_killed_exit(pid: u32) {
    let pidfd = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .and_then(|pid| {
            rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
        });
    if let Some(pidfd) = &pidfd {
        let _ = rustix::process::waitid(
            rustix::process::WaitId::PidFd(std::os::fd::AsFd::as_fd(pidfd)),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
        );
    }
}

/// Elsewhere only the uncontained fallback launches, and tokio reaps a killed child once it is dropped.
#[cfg(not(target_os = "linux"))]
fn await_killed_exit(_pid: u32) {}

#[cfg(target_os = "linux")]
fn spawn_bwrap_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
    env: &BTreeMap<String, String>,
    program: &OsStr,
    program_args: &[OsString],
    io: SpawnIo,
) -> Result<(Child, LaunchStatus, Ack), ContainmentError> {
    let mounts = worker_mounts(spec, paths)?;
    let seccomp_file = create_seccomp_memfd(policy)?;
    let token_fd = launch_token_fd(spec)?;
    let (status, status_child) = std::os::unix::net::UnixStream::pair()?;
    let ack = Ack(status.try_clone()?);
    let forwarder_pipe = paths
        .forwarder_bridge
        .as_ref()
        .map(|_| std::io::pipe())
        .transpose()?;

    let mut args: Vec<OsString> = vec![
        "--unshare-user".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-net".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--clearenv".into(),
    ];
    if policy.disable_userns {
        args.push("--disable-userns".into());
    }
    append_mounts(&mut args, &mounts);
    args.push("--chdir".into());
    args.push(paths.worktree.as_os_str().to_owned());

    for (key, value) in env {
        args.push("--setenv".into());
        args.push(key.into());
        args.push(value.into());
    }
    let map = |fd: OwnedHandle, child_fd: i32| FdMapping {
        parent_fd: fd,
        child_fd,
    };
    let mut mappings = vec![map(status_child.into(), STATUS_CHILD_FD)];
    if let Some(file) = seccomp_file {
        args.push("--seccomp".into());
        args.push(SECCOMP_CHILD_FD.to_string().into());
        mappings.push(map(file.into(), SECCOMP_CHILD_FD));
    }
    let has_token = token_fd.is_some();
    if let Some(fd) = token_fd {
        mappings.push(map(fd, TOKEN_CHILD_FD));
    }
    if let Some(fd) = inherited_fd(spec)? {
        mappings.push(map(fd, INHERITED_CHILD_FD));
    }
    if let Some((read, write)) = forwarder_pipe {
        mappings.push(map(read.into(), FORWARDER_READY_READ_CHILD_FD));
        mappings.push(map(write.into(), FORWARDER_READY_WRITE_CHILD_FD));
    }

    let trampoline = build_fd_close_trampoline(&TrampolinePlan {
        inherited: !spec.inherited_fds.is_empty(),
        max_rss_bytes: spec.max_rss_bytes,
        token: has_token,
        forwarder: paths
            .forwarder_bridge
            .as_deref()
            .zip(paths.egress_sock_path.as_deref()),
    });
    args.push("--".into());
    args.push("/bin/sh".into());
    args.push("-c".into());
    args.push(trampoline.into());
    args.push("--".into());
    args.push(program.to_owned());
    args.extend(program_args.iter().cloned());

    let mut cmd = match &spec.scope_join {
        Some(join) => {
            mappings.push(map(scope_join_fd(join)?, SCOPE_JOIN_CHILD_FD));
            let mut launcher = prefixed_command(&spec.supervisor, &[], OsStr::new("/bin/sh"));
            launcher
                .arg("-c")
                .arg(scope_join_launcher())
                .arg("--")
                .args(&spec.launcher_prefix)
                .arg(&policy.bwrap_binary);
            launcher
        }
        None => prefixed_command(
            &spec.supervisor,
            &spec.launcher_prefix,
            policy.bwrap_binary.as_os_str(),
        ),
    };
    cmd.env_clear()
        .args(&args)
        .process_group(0)
        .stdin(io.stdin)
        .stdout(io.stdout)
        .stderr(io.stderr);
    cmd.fd_mappings(mappings)
        .map_err(|_| ContainmentError::InvalidSpec("colliding child fd mappings".into()))?;
    let child = cmd.spawn();
    // The command owns the daemon-side copies; they must close now or the status pipe never reports EOF.
    drop(cmd);
    let child = child?;

    let status = LaunchStatus::watch(status);
    if let Some(join) = &spec.scope_join
        && let Err(error) = status.await_join(join, LAUNCH_READY_TIMEOUT)
    {
        kill_and_reap(child);
        return Err(error);
    }
    Ok((child, status, ack))
}

fn spawn_uncontained(
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
    env: &BTreeMap<String, String>,
    program: &OsStr,
    program_args: &[OsString],
    io: SpawnIo,
) -> Result<Child, ContainmentError> {
    #[cfg(unix)]
    let inherited = inherited_fd(spec)?;
    #[cfg(not(unix))]
    let _ = inherited_fd(spec)?;
    let mut cmd = prefixed_command(&spec.supervisor, &spec.launcher_prefix, program);
    cmd.env_clear()
        .envs(env)
        .current_dir(&paths.worktree)
        .args(program_args);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.stdin(io.stdin).stdout(io.stdout).stderr(io.stderr);
    if let Some(token) = uncontained_token(spec)? {
        cmd.env(ENV_AGENT_TOKEN, token.as_str());
    }
    #[cfg(unix)]
    if let Some(fd) = inherited {
        cmd.fd_mappings(vec![FdMapping {
            parent_fd: fd,
            child_fd: INHERITED_CHILD_FD,
        }])
        .map_err(|_| ContainmentError::InvalidSpec("colliding child fd mappings".into()))?;
    }
    Ok(cmd.spawn()?)
}

/// A per-launch duplicate of the inherited fd; command-fds dup2s it into [`INHERITED_CHILD_FD`] in the child.
#[cfg(unix)]
fn inherited_fd(spec: &WorkerSandboxSpec) -> Result<Option<OwnedHandle>, ContainmentError> {
    Ok(spec
        .inherited_fds
        .first()
        .map(|fd| fd.try_clone())
        .transpose()?)
}

#[cfg(not(unix))]
fn inherited_fd(spec: &WorkerSandboxSpec) -> Result<Option<OwnedHandle>, ContainmentError> {
    if spec.inherited_fds.is_empty() {
        Ok(None)
    } else {
        Err(ContainmentError::ContainmentUnavailable {
            reason: "inherited file descriptors are unsupported on this platform".into(),
        })
    }
}

/// Marks every fd this process inherited from its parent CLOEXEC, once, before the first launch.
/// Sound because std and tokio open everything CLOEXEC: only fds our own parent leaked lack the flag.
#[cfg(target_os = "linux")]
fn mark_inherited_fds_cloexec() {
    static SWEPT: OnceLock<()> = OnceLock::new();
    SWEPT.get_or_init(|| {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return;
        };
        for fd in entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
            .filter(|fd| *fd > 2)
        {
            if let Ok(flags) = fcntl(fd, FcntlArg::F_GETFD) {
                let flags = FdFlag::from_bits_truncate(flags);
                if !flags.contains(FdFlag::FD_CLOEXEC) {
                    let _ = fcntl(fd, FcntlArg::F_SETFD(flags | FdFlag::FD_CLOEXEC));
                }
            }
        }
    });
}

fn prefixed_command(outer: &[OsString], inner: &[OsString], program: &OsStr) -> Command {
    let mut argv = outer
        .iter()
        .chain(inner.iter())
        .map(OsString::as_os_str)
        .chain(std::iter::once(program));
    let first = argv.next().expect("program is always present");
    let mut cmd = Command::new(first);
    cmd.args(argv);
    cmd
}

/// [`spawn_contained`], then [`PendingLaunch::ready`].
pub fn launch_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<ContainedChild, ContainmentError> {
    spawn_contained(policy, spec, program, args, io)?.ready()
}

/// Spawns `program` contained; with [`WorkerSandboxSpec::scope_join`] the launcher joins the lease scope before
/// bubblewrap forks and the join records its [`JoinOutcome`] (any failure before the launcher could join is
/// `Refused`). A scope join is only honoured contained and never beside a launcher prefix (its own cgroup).
pub fn spawn_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    spawn_for_platform(
        WorkerPlatform::current(),
        policy,
        spec,
        program.as_ref(),
        args,
        io,
    )
}

fn spawn_for_platform(
    platform: WorkerPlatform,
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: &OsStr,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    let launched = spawn_for_platform_inner(platform, policy, spec, program, args, io);
    if let (Err(_), Some(join)) = (&launched, &spec.scope_join) {
        join.settle(JoinOutcome::Refused);
    }
    launched
}

pub fn evaluate_worker_containment_policy(
    platform: WorkerPlatform,
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
) -> Result<ContainmentDecision, ContainmentError> {
    if platform == WorkerPlatform::Linux {
        return Ok(ContainmentDecision::RequireOsContainment);
    }
    let allow_local_trust =
        policy.allow_uncontained_local_workers || spec.allow_uncontained_local_workers;
    if !allow_local_trust {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: format!(
                "OS worker containment is unsupported on {}; explicitly enable allow_uncontained_local_workers for local-trust execution",
                platform.label()
            ),
        });
    }
    if spec.scope_join.is_some() {
        return Err(ContainmentError::JoinRefused {
            reason: format!(
                "lease scope joins require Linux cgroup v2 and bubblewrap, unsupported on {}",
                platform.label()
            ),
        });
    }
    if spec.agent_token_fd.is_some() {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: format!(
                "sealed token fds require Linux memfd, unsupported on {}; pass agent_bearer_token for local-trust launches",
                platform.label()
            ),
        });
    }
    if platform == WorkerPlatform::Windows && !spec.inherited_fds.is_empty() {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: "inherited file descriptors are unsupported on Windows".into(),
        });
    }
    if platform == WorkerPlatform::Windows
        && (spec.mcp_sock_path.is_some()
            || matches!(spec.network_mode, NetworkMode::EgressProxy { .. }))
    {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: "Unix agent sockets are unsupported on Windows".into(),
        });
    }
    Ok(ContainmentDecision::LocalTrustUncontained { platform })
}

fn spawn_for_platform_inner(
    platform: WorkerPlatform,
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: &OsStr,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    if spec.scope_join.is_some() && !spec.launcher_prefix.is_empty() {
        return Err(ContainmentError::JoinRefused {
            reason: "a launcher prefix joins its own cgroup, which would leave the lease scope"
                .into(),
        });
    }
    let decision = evaluate_worker_containment_policy(platform, policy, spec)?;
    let paths = validate_spec(policy, spec)?;
    let env = collect_sandbox_env(spec, &paths);
    let program_args: Vec<OsString> = args.iter().map(|a| a.as_ref().to_owned()).collect();
    match decision {
        ContainmentDecision::LocalTrustUncontained { platform } => {
            tracing::warn!(
                audit = true,
                agent_id = %spec.agent_id,
                platform = platform.label(),
                "launching uncontained local-trust worker because allow_uncontained_local_workers is explicitly enabled"
            );
            let child = spawn_uncontained(spec, &paths, &env, program, &program_args, io)?;
            Ok(ContainedChild {
                child,
                mode: ContainmentMode::UncontainedOverride,
            }
            .into())
        }
        ContainmentDecision::RequireOsContainment => {
            spawn_os_contained(policy, spec, &paths, &env, program, &program_args, io)
        }
    }
}

fn spawn_os_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
    env: &BTreeMap<String, String>,
    program: &OsStr,
    program_args: &[OsString],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    #[cfg(target_os = "linux")]
    mark_inherited_fds_cloexec();

    match probe_containment_available(policy) {
        Ok(_probe) => {
            #[cfg(target_os = "linux")]
            {
                let (child, status, ack) =
                    spawn_bwrap_contained(policy, spec, paths, env, program, program_args, io)?;
                Ok(PendingLaunch {
                    launched: Some(ContainedChild {
                        child,
                        mode: ContainmentMode::Contained,
                    }),
                    handshake: Some(Handshake { status, ack }),
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                unreachable!("Linux OS containment requires a Linux host")
            }
        }
        Err(unavailable) => {
            let allow_uncontained =
                policy.allow_uncontained_local_workers || spec.allow_uncontained_local_workers;
            if !allow_uncontained {
                return Err(unavailable);
            }
            if spec.scope_join.is_some() {
                return Err(ContainmentError::JoinRefused {
                    reason: format!("a lease scope join needs bubblewrap: {unavailable}"),
                });
            }
            tracing::warn!(
                audit = true,
                agent_id = %spec.agent_id,
                reason = %unavailable,
                "launching uncontained local worker because allow_uncontained_local_workers is explicitly enabled"
            );
            let child = spawn_uncontained(spec, paths, env, program, program_args, io)?;
            Ok(ContainedChild {
                child,
                mode: ContainmentMode::UncontainedOverride,
            }
            .into())
        }
    }
}

pub const LAUNCH_CONTEXT_DIR: &str = "launch_context";

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        state_dir: PathBuf,
        worktree: PathBuf,
        sock_dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            // Short root keeps bound socket paths under SUN_LEN.
            let root = PathBuf::from(format!("/tmp/akc-{}", &id[id.len() - 8..]));
            let state_dir = root.join("state");
            let worktree = root.join("worktree");
            std::fs::create_dir_all(&state_dir).expect("state dir");
            std::fs::create_dir_all(&worktree).expect("worktree");
            std::fs::write(state_dir.join(SESSION_TOKEN_FILE), "secret").expect("session token");
            let sock_dir = ensure_agent_socket_dir(&state_dir, "agent-w1").expect("sock dir");
            Self {
                root,
                state_dir,
                worktree,
                sock_dir,
            }
        }

        fn spec(&self, worktree: &Path) -> WorkerSandboxSpec {
            WorkerSandboxSpec::new("agent-w1", worktree, &self.sock_dir)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn plan(
        policy: &ContainmentPolicy,
        spec: &WorkerSandboxSpec,
    ) -> Result<Vec<Mount>, ContainmentError> {
        worker_mounts(spec, &validate_spec(policy, spec)?)
    }

    fn assert_invalid(spec: &WorkerSandboxSpec) {
        assert!(matches!(
            plan(&ContainmentPolicy::new(), spec),
            Err(ContainmentError::InvalidSpec(_))
        ));
    }

    #[test]
    fn rejects_agent_id_traversal_and_state_dir_root_exposure() {
        let fx = Fixture::new();
        assert!(agent_socket_dir(&fx.state_dir, "").is_err());
        assert!(agent_socket_dir(&fx.state_dir, "..").is_err());
        assert!(agent_socket_dir(&fx.state_dir, "../escape").is_err());
        assert!(agent_socket_dir(&fx.state_dir, "a/b").is_err());

        assert_invalid(&WorkerSandboxSpec::new(
            "agent-w1",
            &fx.worktree,
            &fx.state_dir,
        ));
        assert_invalid(&fx.spec(&fx.worktree).with_allowed_ro_path(&fx.state_dir));
        assert_invalid(
            &fx.spec(&fx.worktree)
                .with_network_mode(NetworkMode::EgressProxy {
                    egress_sock_path: fx.state_dir.join("egress.sock"),
                }),
        );
        assert!(plan(&ContainmentPolicy::new(), &fx.spec(&fx.worktree)).is_ok());
    }

    #[test]
    fn refuses_workspace_containing_nested_state_dir() {
        let fx = Fixture::new();
        let nested_state = fx.worktree.join("deep").join(".akort");
        std::fs::create_dir_all(&nested_state).expect("nested state");
        std::fs::write(nested_state.join(SESSION_TOKEN_FILE), "secret").expect("token");
        let nested_sock_dir = ensure_agent_socket_dir(&nested_state, "agent-w1").expect("sock dir");
        assert_invalid(&WorkerSandboxSpec::new(
            "agent-w1",
            &fx.worktree,
            &nested_sock_dir,
        ));
        assert_invalid(&fx.spec(&fx.root));
    }

    #[test]
    fn refuses_mounts_overlapping_state_dir_in_either_direction() {
        let fx = Fixture::new();
        let inside_state = fx.state_dir.join("inside");
        std::fs::create_dir_all(&inside_state).expect("inside state");
        assert_invalid(&fx.spec(&fx.state_dir));
        assert_invalid(&fx.spec(&inside_state));
        assert_invalid(&fx.spec(&fx.worktree).with_allowed_ro_path(&inside_state));
        assert_invalid(&fx.spec(&fx.worktree).with_allowed_ro_path(&fx.root));
        let policy = ContainmentPolicy::new().with_extra_ro_path(&inside_state);
        assert!(matches!(
            plan(&policy, &fx.spec(&fx.worktree)),
            Err(ContainmentError::InvalidSpec(_))
        ));
    }

    #[test]
    fn refuses_symlinked_path_to_state_dir_after_canonicalization() {
        let fx = Fixture::new();
        let link = fx.root.join("innocent");
        std::os::unix::fs::symlink(&fx.state_dir, &link).expect("symlink");
        assert_invalid(&fx.spec(&link));
        assert_invalid(&fx.spec(&fx.worktree).with_allowed_ro_path(&link));
        let token_link = fx.sock_dir.join("mcp.sock");
        std::os::unix::fs::symlink(fx.state_dir.join(SESSION_TOKEN_FILE), &token_link)
            .expect("token symlink");
        assert_invalid(&fx.spec(&fx.worktree).with_mcp_sock_path(&token_link));
    }

    #[test]
    fn ro_state_files_allows_only_canonical_regular_files_in_launch_context() {
        let fx = Fixture::new();
        let state = std::fs::canonicalize(&fx.state_dir).expect("canon state");
        let launch_dir = state.join(crate::harness::workspace::LAUNCH_CONTEXT_DIR);
        std::fs::create_dir_all(&launch_dir).expect("launch_context dir");
        let manifest = launch_dir.join("folders-agent-w1.json");
        std::fs::write(&manifest, br#"{"target_folders":[],"tracked_folders":[]}"#)
            .expect("manifest");
        let ledger = state.join("ledger.db");
        std::fs::write(&ledger, b"secret").expect("ledger");
        let nested_dir = launch_dir.join("nested");
        std::fs::create_dir_all(&nested_dir).expect("nested dir");
        let nested_file = nested_dir.join("folders.json");
        std::fs::write(&nested_file, b"{}").expect("nested file");
        let symlink_in_launch = launch_dir.join("escape.json");
        std::os::unix::fs::symlink(&ledger, &symlink_in_launch).expect("symlink");
        let outside_file = fx.root.join("outside.json");
        std::fs::write(&outside_file, b"{}").expect("outside");

        let spec = fx.spec(&fx.worktree).with_ro_state_file(&manifest);
        let args =
            planned_bwrap_mount_args(&ContainmentPolicy::new(), &spec).expect("valid manifest");
        assert!(args.windows(3).any(|w| w[0] == "--ro-bind"
            && w[1].as_os_str() == manifest.as_os_str()
            && w[2].as_os_str() == manifest.as_os_str()));
        for arg in &args {
            let p = Path::new(arg);
            assert_ne!(p, state.as_path());
            assert_ne!(p, launch_dir.as_path());
            assert_ne!(p, ledger.as_path());
        }

        assert_invalid(&fx.spec(&fx.worktree).with_ro_state_file(&ledger));
        assert_invalid(&fx.spec(&fx.worktree).with_ro_state_file(&launch_dir));
        assert_invalid(&fx.spec(&fx.worktree).with_ro_state_file(&nested_dir));
        assert_invalid(&fx.spec(&fx.worktree).with_ro_state_file(&nested_file));
        assert_invalid(&fx.spec(&fx.worktree).with_ro_state_file(&symlink_in_launch));
        assert_invalid(&fx.spec(&fx.worktree).with_ro_state_file(&outside_file));
        assert_invalid(
            &fx.spec(&fx.worktree)
                .with_ro_state_file(launch_dir.join("missing.json")),
        );
        assert_invalid(
            &fx.spec(&fx.worktree)
                .with_ro_state_file(launch_dir.join("..").join("ledger.db")),
        );
    }

    #[test]
    fn binds_agent_sockets_as_single_files_never_their_directory() {
        let fx = Fixture::new();
        let mcp_sock = fx.sock_dir.join("mcp.sock");
        let egress_sock = fx.sock_dir.join("egress.sock");
        let _mcp = std::os::unix::net::UnixListener::bind(&mcp_sock).expect("bind mcp");
        let _egress = std::os::unix::net::UnixListener::bind(&egress_sock).expect("bind egress");
        let spec = fx.spec(&fx.worktree).with_mcp_sock_path(&mcp_sock);
        let mounts = plan(&ContainmentPolicy::new(), &spec).expect("valid spec");
        let mut args = Vec::new();
        append_mounts(&mut args, &mounts);

        let sock_dir = std::fs::canonicalize(&fx.sock_dir).expect("canon sock dir");
        let state_dir = std::fs::canonicalize(&fx.state_dir).expect("canon state dir");
        let mcp = sock_dir.join("mcp.sock");
        let egress = sock_dir.join("egress.sock");
        assert!(args.windows(3).any(|w| w[0] == "--bind"
            && w[1].as_os_str() == mcp.as_os_str()
            && w[2].as_os_str() == mcp.as_os_str()));
        for arg in &args {
            let path = Path::new(arg);
            assert!(path != sock_dir && path != state_dir && path != egress);
            if path.starts_with(&state_dir) {
                assert!(
                    is_unix_socket(path),
                    "non-socket state path mounted: {arg:?}"
                );
            }
        }
    }

    #[test]
    fn socket_dir_bound_ro_when_both_sockets_granted() {
        let fx = Fixture::new();
        let mcp_sock = fx.sock_dir.join("mcp.sock");
        let egress_sock = fx.sock_dir.join("egress.sock");
        let _mcp = std::os::unix::net::UnixListener::bind(&mcp_sock).expect("bind mcp");
        let _egress = std::os::unix::net::UnixListener::bind(&egress_sock).expect("bind egress");
        let spec = fx
            .spec(&fx.worktree)
            .with_mcp_sock_path(&mcp_sock)
            .with_network_mode(NetworkMode::EgressProxy {
                egress_sock_path: egress_sock.clone(),
            });
        let mounts = plan(&ContainmentPolicy::new(), &spec).expect("valid spec");
        let mut args = Vec::new();
        append_mounts(&mut args, &mounts);

        let sock_dir = std::fs::canonicalize(&fx.sock_dir).expect("canon sock dir");
        let state_dir = std::fs::canonicalize(&fx.state_dir).expect("canon state dir");
        assert!(
            args.windows(3).any(|w| w[0] == "--ro-bind"
                && w[1].as_os_str() == sock_dir.as_os_str()
                && w[2].as_os_str() == sock_dir.as_os_str()),
            "expected --ro-bind for shared agent socket dir"
        );
        for sock in [sock_dir.join("mcp.sock"), sock_dir.join("egress.sock")] {
            assert!(
                !args.iter().any(|arg| Path::new(arg) == sock),
                "individual socket {sock:?} must not be mounted separately when dir is mounted"
            );
        }
        for arg in &args {
            let path = Path::new(arg);
            assert!(path != state_dir);
            if path.starts_with(&state_dir) {
                assert_eq!(path, sock_dir, "unexpected state path mounted: {arg:?}");
            }
        }
    }

    #[test]
    fn rw_paths_bind_writable_before_read_only_paths_and_never_over_state() {
        let fx = Fixture::new();
        let shared = fx.root.join("shared");
        let nested_ro = shared.join("objects");
        std::fs::create_dir_all(&nested_ro).expect("nested");
        let spec = fx
            .spec(&fx.worktree)
            .with_allowed_ro_path(&nested_ro)
            .with_allowed_rw_path(&shared);
        let mounts = plan(&ContainmentPolicy::new(), &spec).expect("valid spec");
        let rw = mounts
            .iter()
            .position(|mount| *mount == Mount::Bind(shared.clone()))
            .expect("rw bind");
        let ro = mounts
            .iter()
            .position(|mount| *mount == Mount::RoBind(nested_ro.clone()))
            .expect("ro bind");
        assert!(rw < ro, "a later rw bind would shadow the nested ro path");
        assert_eq!(
            WorkerSandboxSpec::new("a", &fx.worktree, &fx.sock_dir)
                .allowed_rw_paths
                .len(),
            0
        );

        assert_invalid(&fx.spec(&fx.worktree).with_allowed_rw_path(&fx.state_dir));
        assert_invalid(&fx.spec(&fx.worktree).with_allowed_rw_path(&fx.root));
        assert_invalid(&fx.spec(&fx.worktree).with_allowed_rw_path("/etc"));
        assert_invalid(
            &fx.spec(&fx.worktree)
                .with_allowed_rw_path(fx.root.join("absent")),
        );
    }

    #[test]
    fn refuses_state_dir_nested_under_system_bound_path() {
        let state_dir = std::fs::canonicalize("/usr/share").expect("system path");
        let mounts = os_ro_mounts(None);
        assert!(mounts.contains(&Mount::RoBind("/usr".into())));
        assert!(matches!(
            validate_mounts(&mounts, &state_dir, &[]),
            Err(ContainmentError::InvalidSpec(_))
        ));
        let unrelated = std::env::temp_dir().join("akort-not-mounted");
        assert!(validate_mounts(&mounts, &unrelated, &[]).is_ok());
    }

    fn private_dir(path: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path).expect("private dir");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::canonicalize(path).expect("canon")
    }

    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o7777
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }

    #[test]
    fn private_dir_chain_for_uid_reports_identities_and_refuses_unsafe_levels() {
        use std::os::unix::fs::MetadataExt;
        let fx = Fixture::new();
        let base = std::fs::canonicalize(&fx.state_dir).expect("canon");
        let uid = rustix::process::geteuid().as_raw();
        let parts = [OsStr::new("chain"), OsStr::new("leaf")];
        let identity = |path: &Path| {
            let meta = std::fs::metadata(path).expect("meta");
            (meta.dev(), meta.ino())
        };

        let created =
            open_private_dir_chain_for_uid(&base, &parts, DirChainMode::CreateStrictPrivate, uid)
                .expect("create");
        let leaf = base.join("chain").join("leaf");
        assert!(created.created_leaf);
        assert_eq!(
            created.identities,
            vec![
                identity(&base),
                identity(&base.join("chain")),
                identity(&leaf)
            ]
        );
        assert_eq!(mode_of(&leaf), 0o700);
        let again =
            open_private_dir_chain_for_uid(&base, &parts, DirChainMode::CreateStrictPrivate, uid)
                .expect("re-create");
        assert!(!again.created_leaf);
        assert_eq!(again.identities, created.identities);

        set_mode(&leaf, 0o750);
        let strict = |mode| walk_private_dir_chain(&base, &parts, mode, uid);
        assert!(matches!(
            strict(DirChainMode::VerifyStrictPrivate),
            Err(DirChainError::Unsafe(UnsafeDir {
                reason: "is not private (0700)",
                ..
            }))
        ));
        strict(DirChainMode::VerifyPrivate).expect("0750 is not group-writable");
        strict(DirChainMode::CreateStrictPrivate).expect("tightened");
        assert_eq!(mode_of(&leaf), 0o700);
        assert!(matches!(
            walk_private_dir_chain(&base, &parts, DirChainMode::VerifyStrictPrivate, uid + 1),
            Err(DirChainError::Unsafe(UnsafeDir {
                reason: "is not owned by the expected uid",
                ..
            }))
        ));

        let outside = fx.root.join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, base.join("link")).expect("symlink");
        for mode in [
            DirChainMode::CreateStrictPrivate,
            DirChainMode::VerifyStrictPrivate,
        ] {
            let result =
                walk_private_dir_chain(&base, &[OsStr::new("link"), OsStr::new("x")], mode, uid);
            assert!(
                matches!(result, Err(DirChainError::Unsafe(ref u)) if u.path == base.join("link"))
            );
        }
        assert!(
            !outside.join("x").exists(),
            "nothing created through the symlink"
        );
        assert!(matches!(
            open_private_dir_chain(&base, &[OsStr::new("link")], DirChainMode::VerifyPrivate),
            Err(ContainmentError::InvalidSpec(_))
        ));
    }

    #[test]
    fn binds_per_agent_home_read_write_at_same_path() {
        let fx = Fixture::new();
        assert!(agent_home_dir(&fx.state_dir, "../x").is_err());
        assert!(ensure_agent_home_dir(&fx.state_dir, "..").is_err());
        let state = std::fs::canonicalize(&fx.state_dir).expect("canon");
        set_mode(&private_dir(&state.join("agent-home")), 0o755);
        let home = ensure_agent_home_dir(&fx.state_dir, "agent-w1").expect("agent home");
        assert_eq!(home, state.join("agent-home").join("agent-w1"));
        assert_eq!(mode_of(&home), 0o700);
        assert_eq!(mode_of(home.parent().expect("parent")), 0o700);
        set_mode(&home, 0o777);
        assert_eq!(
            ensure_agent_home_dir(&fx.state_dir, "agent-w1").expect("re-ensure"),
            home
        );
        assert_eq!(mode_of(&home), 0o700);

        let mcp_sock = fx.sock_dir.join("mcp.sock");
        let _mcp = std::os::unix::net::UnixListener::bind(&mcp_sock).expect("bind mcp");
        let nested = private_dir(&home.join("projects"));
        let spec = fx
            .spec(&fx.worktree)
            .with_mcp_sock_path(&mcp_sock)
            .with_rw_path(&home)
            .with_rw_path(&nested);
        let mounts = plan(&ContainmentPolicy::new(), &spec).expect("valid rw spec");
        let mut args = Vec::new();
        append_mounts(&mut args, &mounts);
        for path in [&home, &nested] {
            assert!(args.windows(3).any(|w| w[0] == "--bind"
                && w[1].as_os_str() == path.as_os_str()
                && w[2].as_os_str() == path.as_os_str()));
        }
    }

    #[test]
    fn refuses_rw_path_outside_own_agent_home() {
        let fx = Fixture::new();
        let state = std::fs::canonicalize(&fx.state_dir).expect("canon");
        let other_home = ensure_agent_home_dir(&fx.state_dir, "agent-w2").expect("other home");
        let outside_state = private_dir(&fx.root.join("outside-state"));
        let worktree = std::fs::canonicalize(&fx.worktree).expect("canon");
        let inner_worktree = private_dir(&fx.worktree.join("inner"));
        let root = std::fs::canonicalize(&fx.root).expect("canon");
        let sock_dir = std::fs::canonicalize(&fx.sock_dir).expect("canon");
        for bad in [
            &outside_state,
            &worktree,
            &inner_worktree,
            &root,
            &state,
            &state.join("agent-home"),
            &other_home,
            &private_dir(&state.join("stray")),
            &sock_dir,
            &state.join("agent-sockets"),
            &state.join(SESSION_TOKEN_FILE),
            &PathBuf::from("/tmp"),
        ] {
            assert_invalid(&fx.spec(&fx.worktree).with_rw_path(bad));
        }
    }

    #[test]
    fn binds_an_exact_strict_private_account_home_and_nothing_else_under_accounts() {
        let fx = Fixture::new();
        let state = std::fs::canonicalize(&fx.state_dir).expect("canon");
        let accounts = private_dir(&state.join("accounts"));
        let provider = private_dir(&accounts.join("claude"));
        let home = private_dir(&provider.join("acct-1"));
        let mounts = plan(
            &ContainmentPolicy::new(),
            &fx.spec(&fx.worktree).with_rw_path(&home),
        )
        .expect("account home");
        let mut args = Vec::new();
        append_mounts(&mut args, &mounts);
        assert!(args.windows(3).any(|w| w[0] == "--bind"
            && w[1].as_os_str() == home.as_os_str()
            && w[2].as_os_str() == home.as_os_str()));

        let other_home = ensure_agent_home_dir(&fx.state_dir, "agent-w2").expect("other home");
        let unknown = private_dir(&private_dir(&accounts.join("nope")).join("acct-1"));
        let nested = private_dir(&home.join("sub"));
        for bad in [
            &accounts,
            &provider,
            &nested,
            &unknown,
            &other_home,
            &accounts.join("claude/../claude/acct-1"),
        ] {
            assert_invalid(&fx.spec(&fx.worktree).with_rw_path(bad));
        }

        for dir in [&accounts, &provider, &home] {
            set_mode(dir, 0o750);
            assert_invalid(&fx.spec(&fx.worktree).with_rw_path(&home));
            set_mode(dir, 0o700);
        }

        let target = private_dir(&fx.root.join("victim-account"));
        let linked = provider.join("acct-link");
        std::os::unix::fs::symlink(&target, &linked).expect("symlink");
        assert_invalid(&fx.spec(&fx.worktree).with_rw_path(&linked));
    }

    #[test]
    fn refuses_symlinked_agent_home_without_touching_target() {
        let fx = Fixture::new();
        let state = std::fs::canonicalize(&fx.state_dir).expect("canon");
        let target = private_dir(&fx.root.join("victim"));
        set_mode(&target, 0o755);
        let home_root = private_dir(&state.join("agent-home"));
        std::os::unix::fs::symlink(&target, home_root.join("agent-w1")).expect("symlink");
        assert!(ensure_agent_home_dir(&fx.state_dir, "agent-w1").is_err());
        assert_eq!(mode_of(&target), 0o755);
        assert_invalid(
            &fx.spec(&fx.worktree)
                .with_rw_path(home_root.join("agent-w1")),
        );
    }

    #[test]
    fn refuses_symlinked_agent_home_parent_without_touching_target() {
        let fx = Fixture::new();
        let state = std::fs::canonicalize(&fx.state_dir).expect("canon");
        let target = private_dir(&fx.root.join("victim-root"));
        set_mode(&target, 0o755);
        std::os::unix::fs::symlink(&target, state.join("agent-home")).expect("symlink");
        assert!(ensure_agent_home_dir(&fx.state_dir, "agent-w1").is_err());
        assert_eq!(mode_of(&target), 0o755);
        assert!(!target.join("agent-w1").exists());
        assert_invalid(
            &fx.spec(&fx.worktree)
                .with_rw_path(state.join("agent-home/agent-w1")),
        );
    }

    #[test]
    fn refuses_rw_path_symlink_escape_and_non_normalized_forms() {
        let fx = Fixture::new();
        let home = ensure_agent_home_dir(&fx.state_dir, "agent-w1").expect("agent home");
        let link = fx.root.join("home-link");
        std::os::unix::fs::symlink(&home, &link).expect("symlink");
        assert_invalid(&fx.spec(&fx.worktree).with_rw_path(&link));
        let escape = home.join("escape");
        std::os::unix::fs::symlink(&fx.state_dir, &escape).expect("symlink");
        assert_invalid(&fx.spec(&fx.worktree).with_rw_path(&escape));
        assert_invalid(&fx.spec(&fx.worktree).with_rw_path(home.join("../agent-w1")));
        assert_invalid(&fx.spec(&fx.worktree).with_rw_path("relative/home"));
        assert_invalid(&fx.spec(&fx.worktree).with_rw_path(home.join("missing")));
        let file = home.join("file");
        std::fs::write(&file, "x").expect("file");
        assert_invalid(&fx.spec(&fx.worktree).with_rw_path(&file));
    }

    #[test]
    fn refuses_group_or_world_writable_rw_path_chain() {
        let fx = Fixture::new();
        let home = ensure_agent_home_dir(&fx.state_dir, "agent-w1").expect("agent home");
        let nested = private_dir(&home.join("nested"));
        for dir in [home.parent().expect("parent"), &home, &nested] {
            for mode in [0o777, 0o770, 0o702] {
                set_mode(dir, mode);
                assert_invalid(&fx.spec(&fx.worktree).with_rw_path(&nested));
            }
            set_mode(dir, 0o700);
        }
        assert!(
            plan(
                &ContainmentPolicy::new(),
                &fx.spec(&fx.worktree).with_rw_path(&nested)
            )
            .is_ok()
        );
    }

    fn plan_script(token: bool, forwarder: bool) -> String {
        let bridge = PathBuf::from("/opt/it's/bridge");
        let sock = PathBuf::from("/run/egress.sock");
        build_fd_close_trampoline(&TrampolinePlan {
            inherited: true,
            max_rss_bytes: None,
            token,
            forwarder: forwarder.then_some((bridge.as_path(), sock.as_path())),
        })
    }

    #[test]
    fn trampoline_reads_token_before_sweep_and_signals_ready_last() {
        let script = plan_script(true, true);
        let at = |needle: &str| {
            script
                .find(needle)
                .unwrap_or_else(|| panic!("{needle}: {script}"))
        };
        let read = "IFS= read -r AKORT_AGENT_TOKEN <&3 && [ -n \"$AKORT_AGENT_TOKEN\" ] || exit 97; exec 3<&-;";
        assert!(script.starts_with(read), "{script}");
        assert!(at(read) < at("for f in /proc/self/fd/*"));
        assert!(at("for f in /proc/self/fd/*") < at("egress 127.0.0.1:3128"));
        assert!(at("egress 127.0.0.1:3128") < at("export HTTPS_PROXY="));
        assert!(at("export HTTPS_PROXY=") < at("export AKORT_AGENT_TOKEN;"));
        assert!(at("export AKORT_AGENT_TOKEN;") < at("printf R >&4"));
        let forwarder_cmd = &script[at("egress 127.0.0.1:3128")..at("export HTTPS_PROXY=")];
        assert!(forwarder_cmd.contains("4>&- 5>&- 9>&-"), "{forwarder_cmd}");
        assert!(at("printf R >&4") < at("exec 4>&-"));
        assert!(
            script.ends_with(
                "printf R >&4 || exit 99; IFS= read -r akort_ack <&4 && [ \"$akort_ack\" = A ] || exit 95; exec 4>&-; exec \"$@\""
            ),
            "{script}"
        );
        assert!(script.contains("--ready-fd 6"), "{script}");
        assert!(script.contains("0|1|2|4|5|6|9)"), "{script}");
        assert!(script.contains(r"'/opt/it'\''s/bridge'"), "{script}");
        assert!(!script.contains(TEST_BEARER));
    }

    #[test]
    fn trampoline_without_token_or_forwarder_only_sweeps_and_signals() {
        let script = plan_script(false, false);
        assert!(!script.contains("AKORT_AGENT_TOKEN") && !script.contains("egress"));
        assert!(script.contains("0|1|2|4|9)"), "{script}");
        assert!(script.contains("printf R >&4"));
    }

    /// Whether `script` has a redirection naming an fd of two or more digits, which dash rejects.
    fn names_multi_digit_fd(script: &str) -> bool {
        let bytes = script.as_bytes();
        let digits_before = |at: usize| {
            bytes[..at]
                .iter()
                .rev()
                .take_while(|b| b.is_ascii_digit())
                .count()
        };
        let digits_after = |at: usize| {
            bytes[at..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count()
        };
        script
            .match_indices("<&")
            .chain(script.match_indices(">&"))
            .any(|(at, _)| digits_before(at) >= 2 || digits_after(at + 2) >= 2)
    }

    #[test]
    fn trampoline_never_names_a_multi_digit_fd() {
        let bridge = PathBuf::from("/opt/bridge");
        let sock = PathBuf::from("/run/egress.sock");
        let script = build_fd_close_trampoline(&TrampolinePlan {
            inherited: true,
            max_rss_bytes: None,
            token: true,
            forwarder: Some((bridge.as_path(), sock.as_path())),
        });
        assert!(!names_multi_digit_fd(&script), "{script}");
        assert!(
            script.contains(") ;; [3-9]) eval"),
            "the sweep may only close single-digit fds: {script}"
        );
        assert!(names_multi_digit_fd("exec 10<&-") && names_multi_digit_fd("cmd 12>&-"));
        assert!(!names_multi_digit_fd("exec 9<&- 4>&-"));
    }

    /// Runs the production trampoline under `shell` outside bubblewrap: `R`, then only the ack lets the program exec.
    fn trampoline_run(shell: &Path, marker: &Path, acked: bool) -> std::process::ExitStatus {
        use std::io::Read;
        let script = build_fd_close_trampoline(&TrampolinePlan {
            inherited: true,
            max_rss_bytes: None,
            token: false,
            forwarder: None,
        });
        let (status, status_child) = std::os::unix::net::UnixStream::pair().expect("status socket");
        let ack = Ack(status.try_clone().expect("ack"));
        let mut cmd = std::process::Command::new(shell);
        cmd.arg("-c")
            .arg(script)
            .args(["--", "/bin/sh", "-c", "touch \"$0\""])
            .arg(marker);
        cmd.fd_mappings(vec![FdMapping {
            parent_fd: status_child.into(),
            child_fd: STATUS_CHILD_FD,
        }])
        .expect("fd mappings");
        let mut child = cmd.spawn().expect("spawn");
        drop(cmd);
        let mut ready = [0u8; 1];
        (&status).read_exact(&mut ready).expect("ready byte");
        assert_eq!(&ready, b"R");
        assert!(!marker.exists(), "the program ran before its release");
        if acked {
            ack.release().expect("ack");
        }
        drop(ack);
        child.wait().expect("wait")
    }

    fn assert_execs_only_after_ack(shell: &Path) {
        let fx = Fixture::new();
        let marker = fx.worktree.join("ran");
        let refused = trampoline_run(shell, &marker, false);
        assert_eq!(refused.code(), Some(95), "{}", shell.display());
        assert!(!marker.exists(), "a closed ack must never exec the program");
        assert!(trampoline_run(shell, &marker, true).success());
        assert!(marker.exists());
    }

    #[test]
    fn trampoline_execs_only_after_the_launcher_ack() {
        assert_execs_only_after_ack(Path::new("/bin/sh"));
    }

    #[test]
    fn trampoline_runs_under_a_strict_posix_sh() {
        let fx = Fixture::new();
        let busybox = ["/usr/bin/busybox", "/bin/busybox"]
            .into_iter()
            .map(Path::new)
            .find(|path| path.is_file())
            .map(|busybox| {
                let sh = fx.root.join("sh");
                std::os::unix::fs::symlink(busybox, &sh).expect("busybox sh applet");
                sh
            });
        let shells: Vec<PathBuf> = ["/usr/bin/dash", "/bin/dash", "/usr/bin/posh", "/bin/posh"]
            .into_iter()
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .chain(busybox)
            .collect();
        if shells.is_empty() {
            eprintln!(
                "SKIPPED trampoline_runs_under_a_strict_posix_sh: no dash, posh or busybox on this host"
            );
            return;
        }
        for shell in shells {
            assert_execs_only_after_ack(&shell);
        }
    }

    const TEST_BEARER: &str = "bearer-0123456789";

    #[test]
    fn sealed_token_fd_is_cloexec_sealed_and_reopens_at_offset_zero() {
        use rustix::fs::{SealFlags, fcntl_get_seals};
        use std::io::Read;
        let fd = seal_agent_token(TEST_BEARER).expect("seal");
        assert!(
            rustix::io::fcntl_getfd(&fd)
                .expect("getfd")
                .contains(rustix::io::FdFlags::CLOEXEC)
        );
        assert!(
            fcntl_get_seals(&fd)
                .expect("seals")
                .contains(SealFlags::WRITE | SealFlags::SEAL)
        );
        for _ in 0..2 {
            let copy = reopen_token_fd(&fd).expect("reopen");
            assert!(
                rustix::io::fcntl_getfd(&copy)
                    .expect("getfd")
                    .contains(rustix::io::FdFlags::CLOEXEC)
            );
            let mut text = String::new();
            std::fs::File::from(copy)
                .read_to_string(&mut text)
                .expect("read");
            assert_eq!(text, format!("{TEST_BEARER}\n"));
        }
        for bad in ["", "a\nb", "a\0b", "a\r"] {
            assert!(matches!(
                seal_agent_token(bad),
                Err(ContainmentError::InvalidSpec(_))
            ));
        }
    }

    #[test]
    fn bearer_never_enters_sandbox_env_and_token_sources_are_exclusive() {
        let fx = Fixture::new();
        let spec = fx.spec(&fx.worktree).with_agent_bearer_token(TEST_BEARER);
        let paths = validate_spec(&ContainmentPolicy::new(), &spec).expect("valid");
        let env = collect_sandbox_env(&spec, &paths);
        assert!(!env.values().any(|value| value.contains(TEST_BEARER)));
        assert!(!env.contains_key(ENV_AGENT_TOKEN));
        let both = spec.with_agent_token_fd(seal_agent_token(TEST_BEARER).expect("seal"));
        assert!(matches!(
            launch_token_fd(&both),
            Err(ContainmentError::InvalidSpec(_))
        ));
        assert_invalid(
            &fx.spec(&fx.worktree)
                .with_extra_env(ENV_AGENT_TOKEN, TEST_BEARER),
        );
    }

    #[test]
    fn refuses_a_second_inherited_fd_and_forwarder_without_egress_proxy() {
        let fx = Fixture::new();
        let fd = || seal_agent_token(TEST_BEARER).expect("an fd");
        let one = fx.spec(&fx.worktree).with_inherited_fd(fd());
        assert!(plan(&ContainmentPolicy::new(), &one).is_ok());
        assert_invalid(&one.with_inherited_fd(fd()));
        assert_invalid(&fx.spec(&fx.worktree).with_egress_forwarder("/bin/sh"));
        let egress_sock = fx.sock_dir.join("egress.sock");
        let _egress = std::os::unix::net::UnixListener::bind(&egress_sock).expect("bind egress");
        let spec = fx
            .spec(&fx.worktree)
            .with_network_mode(NetworkMode::EgressProxy {
                egress_sock_path: egress_sock,
            })
            .with_egress_forwarder("/bin/sh");
        let mounts = plan(&ContainmentPolicy::new(), &spec).expect("valid forwarder spec");
        let bridge = std::fs::canonicalize("/bin/sh").expect("canon");
        assert!(mounts.contains(&Mount::RoBind(bridge)));
        assert_invalid(&spec.with_egress_forwarder("/nonexistent/bridge"));
    }

    /// The status bytes a launch wrote (writer held open unless `eof`), read with or without a scope join.
    fn status_outcome(
        bytes: &[u8],
        timeout: std::time::Duration,
        join: Option<&ScopeJoin>,
        eof: bool,
    ) -> Result<(), String> {
        use std::io::Write;
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        writer.write_all(bytes).expect("write");
        let writer = (!eof).then_some(writer);
        let status = LaunchStatus::watch(reader);
        let result = join
            .map_or(Ok(()), |join| status.await_join(join, timeout))
            .and_then(|()| status.await_ready(timeout));
        drop(writer);
        result.map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn a_launcher_prefix_never_combines_with_a_lease_scope_join() {
        let fx = Fixture::new();
        let marker = fx.worktree.join("ran");
        // A writable stand-in for `cgroup.procs`, so only the refusal (not a failed write) can stop the launch.
        let (_procs_reader, procs) = std::io::pipe().expect("pipe");
        let join = ScopeJoin::new(procs.into());
        let spec = fx
            .spec(&fx.worktree)
            .with_scope_join(Some(join.clone()))
            .with_launcher_prefix(["/usr/bin/env"]);
        let script = format!("touch {}", marker.display());
        let refused = launch_contained(
            &ContainmentPolicy::new(),
            &spec,
            "/bin/sh",
            &["-c", script.as_str()],
            SpawnIo::default(),
        );
        assert!(matches!(refused, Err(ContainmentError::JoinRefused { .. })));
        assert_eq!(join.outcome(), Some(JoinOutcome::Refused));
        assert!(!marker.exists(), "a refused launch must exec nothing");
    }

    #[tokio::test]
    async fn supervisor_prefixes_bwrap_and_allows_scope_join() {
        use std::os::unix::fs::PermissionsExt;
        let policy = ContainmentPolicy::new();
        if probe_containment_available(&policy).is_err() {
            eprintln!("SKIPPED supervisor_prefixes_bwrap_and_allows_scope_join: bwrap unavailable");
            return;
        }
        let fx = Fixture::new();
        let sup_log = fx.root.join("sup.log");
        let sup = fx.root.join("sup.sh");
        std::fs::write(
            &sup,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\nexec \"$@\"\n",
                sup_log.display()
            ),
        )
        .expect("write supervisor");
        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let marker_plain = fx.worktree.join("plain");
        let spec_plain = fx.spec(&fx.worktree).with_supervisor([sup.as_os_str()]);
        let script_plain = format!("touch {}", marker_plain.display());
        let mut child = launch_contained(
            &policy,
            &spec_plain,
            "/bin/sh",
            &["-c", script_plain.as_str()],
            SpawnIo::default(),
        )
        .expect("contained launch with supervisor");
        assert_eq!(child.mode, ContainmentMode::Contained);
        assert!(child.child.wait().await.expect("wait").success());
        assert!(marker_plain.exists());

        let (_procs_reader, procs) = std::io::pipe().expect("pipe");
        let join = ScopeJoin::new(procs.into());
        let marker_join = fx.worktree.join("joined");
        let spec_join = fx
            .spec(&fx.worktree)
            .with_scope_join(Some(join.clone()))
            .with_supervisor([sup.as_os_str()]);
        let script_join = format!("touch {}", marker_join.display());
        let mut child = launch_contained(
            &policy,
            &spec_join,
            "/bin/sh",
            &["-c", script_join.as_str()],
            SpawnIo::default(),
        )
        .expect("contained launch with supervisor and scope join");
        assert_eq!(child.mode, ContainmentMode::Contained);
        assert_eq!(join.outcome(), Some(JoinOutcome::Joined));
        assert!(child.child.wait().await.expect("wait").success());
        assert!(marker_join.exists());

        let logged = std::fs::read_to_string(&sup_log).expect("read sup log");
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(
            lines,
            vec![policy.bwrap_binary.to_string_lossy().as_ref(), "/bin/sh"],
            "supervisor must wrap bwrap without scope_join and /bin/sh with scope_join"
        );
    }

    #[tokio::test]
    async fn supervisor_prefixes_uncontained_launch() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new();
        let sup_log = fx.root.join("sup-uncontained.log");
        let sup = fx.root.join("sup.sh");
        std::fs::write(
            &sup,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" > \"{}\"\nexec \"$@\"\n",
                sup_log.display()
            ),
        )
        .expect("write supervisor");
        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let marker = fx.worktree.join("ran");
        let policy = ContainmentPolicy::new()
            .with_bwrap_binary("/nonexistent/bwrap")
            .with_allow_uncontained_local_workers(true);
        let spec = fx.spec(&fx.worktree).with_supervisor([sup.as_os_str()]);
        let script = format!("touch {}", marker.display());
        let mut child = launch_contained(
            &policy,
            &spec,
            "/bin/sh",
            &["-c", script.as_str()],
            SpawnIo::default(),
        )
        .expect("uncontained launch with supervisor");
        assert_eq!(child.mode, ContainmentMode::UncontainedOverride);
        assert!(child.child.wait().await.expect("wait").success());
        assert!(marker.exists());
        assert_eq!(
            std::fs::read_to_string(&sup_log).expect("sup log").trim(),
            "/bin/sh"
        );
    }

    #[tokio::test]
    async fn contained_worker_resolves_a_rebound_mcp_socket() {
        use std::os::unix::fs::MetadataExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let policy = ContainmentPolicy::new();
        if probe_containment_available(&policy).is_err() {
            eprintln!("SKIPPED contained_worker_resolves_a_rebound_mcp_socket: bwrap unavailable");
            return;
        }
        let fx = Fixture::new();
        let mcp_sock = fx.sock_dir.join("mcp.sock");
        let egress_sock = fx.sock_dir.join("egress.sock");
        let listener1 = std::os::unix::net::UnixListener::bind(&mcp_sock).expect("bind mcp 1");
        let _egress = std::os::unix::net::UnixListener::bind(&egress_sock).expect("bind egress");
        let ino1 = std::fs::symlink_metadata(&mcp_sock).expect("meta 1").ino();
        let canon_mcp = std::fs::canonicalize(&fx.sock_dir)
            .expect("canon sock dir")
            .join("mcp.sock");
        let spec = fx
            .spec(&fx.worktree)
            .with_mcp_sock_path(&mcp_sock)
            .with_network_mode(NetworkMode::EgressProxy {
                egress_sock_path: egress_sock.clone(),
            });
        let script = format!(
            "ls -i '{}' | awk '{{print $1}}'; read _dummy; ls -i '{}' | awk '{{print $1}}'",
            canon_mcp.display(),
            canon_mcp.display()
        );
        let mut launched = launch_contained(
            &policy,
            &spec,
            "/bin/sh",
            &["-c", script.as_str()],
            SpawnIo {
                stdin: Stdio::piped(),
                stdout: Stdio::piped(),
                stderr: Stdio::piped(),
            },
        )
        .expect("contained launch");
        assert_eq!(launched.mode, ContainmentMode::Contained);
        let mut stdin = launched.child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(launched.child.stdout.take().expect("stdout"));

        let mut line1 = String::new();
        stdout.read_line(&mut line1).await.expect("first inode");
        let seen1: u64 = line1.trim().parse().expect("parse first inode");
        assert_eq!(seen1, ino1);

        drop(listener1);
        std::fs::rename(&mcp_sock, fx.root.join("old.sock")).expect("move old socket");
        let _listener2 = std::os::unix::net::UnixListener::bind(&mcp_sock).expect("bind mcp 2");
        let ino2 = std::fs::symlink_metadata(&mcp_sock).expect("meta 2").ino();

        stdin.write_all(b"go\n").await.expect("signal worker");
        stdin.flush().await.expect("flush");
        let mut line2 = String::new();
        stdout.read_line(&mut line2).await.expect("second inode");
        let seen2: u64 = line2.trim().parse().expect("parse second inode");
        assert_eq!(seen2, ino2);
        assert_ne!(
            seen1, seen2,
            "rebound socket must resolve to the new inode inside bwrap"
        );
        assert!(launched.child.wait().await.expect("wait").success());
    }

    fn unused_join() -> ScopeJoin {
        let (reader, _) = std::io::pipe().expect("pipe");
        ScopeJoin::new(reader.into())
    }

    #[test]
    fn launch_ready_accepts_only_the_ready_byte() {
        let short = std::time::Duration::from_millis(100);
        let long = std::time::Duration::from_secs(10);
        assert_eq!(status_outcome(b"R", long, None, false), Ok(()));
        let wrong = status_outcome(b"X", long, None, false).expect_err("wrong byte");
        assert!(wrong.contains("unexpected readiness byte"), "{wrong}");
        let timed_out = status_outcome(b"", short, None, false).expect_err("timeout");
        assert!(timed_out.contains("not ready within 100ms"), "{timed_out}");
        let eof = status_outcome(b"", long, None, true).expect_err("eof");
        assert!(eof.contains("exited before signalling readiness"), "{eof}");
    }

    #[test]
    fn scope_join_needs_its_acknowledgement_before_ready() {
        let short = std::time::Duration::from_millis(100);
        let long = std::time::Duration::from_secs(10);
        let joined = unused_join();
        assert_eq!(status_outcome(b"JR", long, Some(&joined), false), Ok(()));
        assert_eq!(joined.outcome(), Some(JoinOutcome::Joined));

        let refused = unused_join();
        let error = status_outcome(b"", long, Some(&refused), true).expect_err("eof before J");
        assert!(error.contains("lease scope join refused"), "{error}");
        assert_eq!(refused.outcome(), Some(JoinOutcome::Refused));

        let silent = unused_join();
        let error = status_outcome(b"", short, Some(&silent), false).expect_err("no J");
        assert!(error.contains("unacknowledged"), "{error}");
        assert_eq!(silent.outcome(), Some(JoinOutcome::Unconfirmed));

        // A bare ready byte is not a join: the launcher never ran.
        let skipped = unused_join();
        assert!(status_outcome(b"R", long, Some(&skipped), false).is_err());
        assert_eq!(skipped.outcome(), Some(JoinOutcome::Unconfirmed));

        let late = unused_join();
        let error = status_outcome(b"J", long, Some(&late), true).expect_err("joined, never ready");
        assert!(
            error.contains("exited before signalling readiness"),
            "{error}"
        );
        assert_eq!(late.outcome(), Some(JoinOutcome::Joined));
    }

    #[test]
    fn uncontained_token_prefers_direct_env_and_rejects_two_sources() {
        let fx = Fixture::new();
        let plain = fx.spec(&fx.worktree);
        assert!(uncontained_token(&plain).expect("none").is_none());
        let string = plain.clone().with_agent_bearer_token(TEST_BEARER);
        let token = uncontained_token(&string).expect("string").expect("token");
        assert_eq!(token.as_str(), TEST_BEARER);
        let fd = plain
            .clone()
            .with_agent_token_fd(seal_agent_token(TEST_BEARER).expect("seal"));
        let token = uncontained_token(&fd).expect("fd").expect("token");
        assert_eq!(token.as_str(), TEST_BEARER);
        let both = string.with_agent_token_fd(seal_agent_token(TEST_BEARER).expect("seal"));
        assert!(matches!(
            uncontained_token(&both),
            Err(ContainmentError::InvalidSpec(_))
        ));
    }

    #[test]
    fn the_probe_seccomp_memfd_is_never_inheritable() {
        let file = create_seccomp_memfd(&ContainmentPolicy::new())
            .expect("memfd")
            .expect("seccomp is on by default");
        let flags = rustix::io::fcntl_getfd(&file).expect("getfd");
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC), "{flags:?}");
    }

    #[test]
    fn refuses_launch_when_seccomp_filter_missing_for_arch() {
        assert!(matches!(
            require_seccomp_program(None),
            Err(ContainmentError::ContainmentUnavailable { .. })
        ));
        assert!(require_seccomp_program(build_seccomp_bpf()).is_ok());
    }
}

#[cfg(test)]
mod local_trust_policy_tests {
    use super::*;

    fn fixture() -> (PathBuf, PathBuf, PathBuf) {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = std::env::temp_dir().join(format!("aklt-{}", &id[id.len() - 12..]));
        let state_dir = root.join("state");
        let worktree = root.join("worktree");
        let sock_dir = ensure_agent_socket_dir(&state_dir, "agent-w1").expect("sock dir");
        std::fs::create_dir_all(&worktree).expect("worktree");
        (root, worktree, sock_dir)
    }

    fn spec(worktree: &Path, sock_dir: &Path) -> WorkerSandboxSpec {
        WorkerSandboxSpec::new("agent-w1", worktree, sock_dir)
    }

    #[test]
    fn non_linux_platforms_deny_by_default_and_allow_explicit_local_trust() {
        for platform in [WorkerPlatform::MacOs, WorkerPlatform::Windows] {
            let default = evaluate_worker_containment_policy(
                platform,
                &ContainmentPolicy::new(),
                &WorkerSandboxSpec::new("agent-w1", "/tmp", "/tmp/agent-sockets/agent-w1"),
            )
            .expect_err("default denial");
            assert!(matches!(
                default,
                ContainmentError::ContainmentUnavailable { .. }
            ));
            let message = default.to_string();
            assert!(message.contains(platform.label()), "{message}");
            assert!(
                message.contains("allow_uncontained_local_workers"),
                "{message}"
            );

            let spec = WorkerSandboxSpec::new("agent-w1", "/tmp", "/tmp/agent-sockets/agent-w1");
            assert!(matches!(
                evaluate_worker_containment_policy(
                    platform,
                    &ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
                    &spec,
                ),
                Ok(ContainmentDecision::LocalTrustUncontained { platform: p }) if p == platform
            ));
            assert!(matches!(
                evaluate_worker_containment_policy(
                    platform,
                    &ContainmentPolicy::new(),
                    &spec.with_allow_uncontained_local_workers(true),
                ),
                Ok(ContainmentDecision::LocalTrustUncontained { platform: p }) if p == platform
            ));
        }
        assert!(matches!(
            evaluate_worker_containment_policy(
                WorkerPlatform::Linux,
                &ContainmentPolicy::new(),
                &WorkerSandboxSpec::new("agent-w1", "/tmp", "/tmp/agent-sockets/agent-w1"),
            ),
            Ok(ContainmentDecision::RequireOsContainment)
        ));
    }

    const MARKER_ENV: &str = "AKORT_MARKER";

    fn with_marker(spec: WorkerSandboxSpec, marker: &Path) -> WorkerSandboxSpec {
        // Windows `cmd.exe /C` rejects nested quote escapes under Wine and breaks on spaces in `%TEMP%`;
        // `spawn_uncontained` sets `current_dir` to `worktree`, so passing the bare filename works everywhere.
        #[cfg(windows)]
        let value = marker
            .file_name()
            .expect("marker file name")
            .to_string_lossy()
            .into_owned();
        #[cfg(not(windows))]
        let value = marker.display().to_string();
        spec.with_extra_env(MARKER_ENV, value)
    }

    #[cfg(unix)]
    fn touch_command() -> (&'static str, Vec<String>) {
        (
            "/bin/sh",
            vec!["-c".into(), "touch \"$AKORT_MARKER\"".into()],
        )
    }

    #[cfg(windows)]
    fn touch_command() -> (&'static str, Vec<String>) {
        (
            "cmd.exe",
            vec!["/C".into(), "echo ran>%AKORT_MARKER%".into()],
        )
    }

    #[cfg(unix)]
    fn print_token_command() -> (&'static str, Vec<String>) {
        (
            "/bin/sh",
            vec!["-c".into(), "printf '%s' \"$AKORT_AGENT_TOKEN\"".into()],
        )
    }

    #[cfg(windows)]
    fn print_token_command() -> (&'static str, Vec<String>) {
        (
            "cmd.exe",
            vec!["/C".into(), "echo %AKORT_AGENT_TOKEN%".into()],
        )
    }

    const LOCAL_TRUST_AUDIT: &str = "launching uncontained local-trust worker";

    #[derive(Clone, Default)]
    struct AuditCapture(Arc<std::sync::Mutex<Vec<(String, bool)>>>);

    impl AuditCapture {
        fn local_trust_launches(&self) -> usize {
            self.0
                .lock()
                .expect("capture lock")
                .iter()
                .filter(|(message, audit)| *audit && message.contains(LOCAL_TRUST_AUDIT))
                .count()
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AuditCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut visitor = AuditVisitor::default();
            event.record(&mut visitor);
            self.0
                .lock()
                .expect("capture lock")
                .push((visitor.message, visitor.audit));
        }
    }

    #[derive(Default)]
    struct AuditVisitor {
        message: String,
        audit: bool,
    }

    impl tracing::field::Visit for AuditVisitor {
        fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
            if field.name() == "audit" {
                self.audit = value;
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.message = format!("{value:?}");
            }
        }
    }

    fn capture_audit<T>(launch: impl FnOnce() -> T) -> (T, AuditCapture) {
        use tracing_subscriber::layer::SubscriberExt;
        let capture = AuditCapture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        let out = tracing::subscriber::with_default(subscriber, launch);
        (out, capture)
    }

    #[tokio::test]
    async fn non_linux_default_denial_never_executes_the_program() {
        let (root, worktree, sock_dir) = fixture();
        for platform in [WorkerPlatform::MacOs, WorkerPlatform::Windows] {
            let marker = worktree.join(format!("ran-{}", platform.label()));
            let spec = with_marker(spec(&worktree, &sock_dir), &marker);
            let (program, args) = touch_command();
            let (launched, audit) = capture_audit(|| {
                spawn_for_platform(
                    platform,
                    &ContainmentPolicy::new(),
                    &spec,
                    OsStr::new(program),
                    &args,
                    SpawnIo::piped(),
                )
            });
            assert_eq!(audit.local_trust_launches(), 0, "{platform:?}");
            let error = launched.err().expect("default denial");
            assert!(matches!(
                error,
                ContainmentError::ContainmentUnavailable { .. }
            ));
            let message = error.to_string();
            assert!(message.contains(platform.label()), "{message}");
            assert!(
                message.contains("allow_uncontained_local_workers"),
                "{message}"
            );
            assert!(!marker.exists(), "the refused command must not run");

            let launched = spawn_for_platform(
                platform,
                &ContainmentPolicy::new(),
                &spec.with_allow_uncontained_local_workers(true),
                OsStr::new(program),
                &args,
                SpawnIo::piped(),
            )
            .unwrap_or_else(|error| panic!("{platform:?}: {error}"));
            let child = launched.ready_async().await.expect("ready");
            let output = child.child.wait_with_output().await.expect("wait");
            assert!(output.status.success(), "{platform:?}: {output:?}");
            assert!(
                marker.exists(),
                "{platform:?}: the allowed command creates the marker"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn non_linux_explicit_opt_in_launches_uncontained_with_agent_token() {
        let (root, worktree, sock_dir) = fixture();
        let token = "bearer-local-trust-0123456789";
        for platform in [WorkerPlatform::MacOs, WorkerPlatform::Windows] {
            for (label, policy, spec) in [
                (
                    "policy",
                    ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
                    spec(&worktree, &sock_dir).with_agent_bearer_token(token),
                ),
                (
                    "spec",
                    ContainmentPolicy::new(),
                    spec(&worktree, &sock_dir)
                        .with_agent_bearer_token(token)
                        .with_allow_uncontained_local_workers(true),
                ),
            ] {
                let (program, args) = print_token_command();
                let (launched, audit) = capture_audit(|| {
                    spawn_for_platform(
                        platform,
                        &policy,
                        &spec,
                        OsStr::new(program),
                        &args,
                        SpawnIo::piped(),
                    )
                });
                let launched =
                    launched.unwrap_or_else(|error| panic!("{platform:?}/{label}: {error}"));
                assert_eq!(audit.local_trust_launches(), 1, "{platform:?}/{label}");
                let child = launched
                    .ready_async()
                    .await
                    .unwrap_or_else(|error| panic!("{platform:?}/{label}: {error}"));
                assert_eq!(child.mode, ContainmentMode::UncontainedOverride);
                let output = child
                    .child
                    .wait_with_output()
                    .await
                    .unwrap_or_else(|error| panic!("{platform:?}/{label}: {error}"));
                assert!(output.status.success(), "{platform:?}/{label}");
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout).trim_end_matches(['\r', '\n']),
                    token
                );
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn non_linux_local_trust_refuses_scope_join_token_fd_and_windows_inherited_fd() {
        let (root, worktree, sock_dir) = fixture();
        for platform in [WorkerPlatform::MacOs, WorkerPlatform::Windows] {
            let (reader, _writer) = std::io::pipe().expect("pipe");
            #[cfg(unix)]
            let join = ScopeJoin::new(reader.into());
            #[cfg(not(unix))]
            let join = {
                let _ = reader;
                ScopeJoin::new(ProcsFd::default())
            };
            let marker = worktree.join(format!("joined-{}", platform.label()));
            let spec = with_marker(spec(&worktree, &sock_dir), &marker)
                .with_scope_join(Some(join))
                .with_allow_uncontained_local_workers(true);
            let (program, args) = touch_command();
            let error = spawn_for_platform(
                platform,
                &ContainmentPolicy::new(),
                &spec,
                OsStr::new(program),
                &args,
                SpawnIo::piped(),
            )
            .err()
            .expect("scope join refusal");
            assert!(
                matches!(error, ContainmentError::JoinRefused { .. }),
                "{platform:?}: {error}"
            );
            assert_eq!(
                spec.scope_join.as_ref().unwrap().outcome(),
                Some(JoinOutcome::Refused)
            );
            assert!(
                !marker.exists(),
                "{platform:?}: the refused command must not run"
            );

            for (label, policy, spec) in [
                (
                    "policy",
                    ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
                    spec_with_token_fd(&worktree, &sock_dir),
                ),
                (
                    "spec",
                    ContainmentPolicy::new(),
                    spec_with_token_fd(&worktree, &sock_dir)
                        .with_allow_uncontained_local_workers(true),
                ),
            ] {
                let error = evaluate_worker_containment_policy(platform, &policy, &spec)
                    .expect_err("token fd refusal");
                assert!(
                    matches!(error, ContainmentError::ContainmentUnavailable { .. }),
                    "{platform:?}/{label}: {error}"
                );
            }
        }

        let windows_spec = spec(&worktree, &sock_dir)
            .with_inherited_fd(test_handle())
            .with_allow_uncontained_local_workers(true);
        let error = evaluate_worker_containment_policy(
            WorkerPlatform::Windows,
            &ContainmentPolicy::new(),
            &windows_spec,
        )
        .expect_err("Windows inherited fd refusal");
        assert!(matches!(
            error,
            ContainmentError::ContainmentUnavailable { .. }
        ));

        let local_trust = || spec(&worktree, &sock_dir).with_allow_uncontained_local_workers(true);
        for (label, windows_spec) in [
            (
                "mcp socket",
                local_trust().with_mcp_sock_path(sock_dir.join("mcp.sock")),
            ),
            (
                "egress proxy",
                local_trust().with_network_mode(NetworkMode::EgressProxy {
                    egress_sock_path: sock_dir.join("egress.sock"),
                }),
            ),
            (
                "two inherited fds",
                local_trust()
                    .with_inherited_fd(test_handle())
                    .with_inherited_fd(test_handle()),
            ),
        ] {
            let marker = worktree.join(format!("ran-{}", label.replace(' ', "-")));
            let (program, args) = touch_command();
            let error = spawn_for_platform(
                WorkerPlatform::Windows,
                &ContainmentPolicy::new(),
                &with_marker(windows_spec, &marker),
                OsStr::new(program),
                &args,
                SpawnIo::piped(),
            )
            .err()
            .expect("Windows refusal");
            assert!(
                matches!(error, ContainmentError::ContainmentUnavailable { .. }),
                "{label}: {error}"
            );
            assert!(
                !marker.exists(),
                "{label}: the refused command must not run"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn try_kill_process_group_kills_the_whole_group() {
        let (root, worktree, sock_dir) = fixture();
        let launched = spawn_for_platform(
            WorkerPlatform::MacOs,
            &ContainmentPolicy::new(),
            &spec(&worktree, &sock_dir).with_allow_uncontained_local_workers(true),
            OsStr::new("/bin/sh"),
            &["-c", "sleep 60 & echo $!; wait"],
            SpawnIo::piped(),
        )
        .expect("launch");
        let mut child = launched.ready_async().await.expect("ready");
        let leader = child.child.id().expect("leader pid");
        let mut stdout = tokio::io::BufReader::new(child.child.stdout.take().expect("stdout"));
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut line)
            .await
            .expect("descendant pid");
        let descendant: u32 = line.trim().parse().expect("numeric descendant pid");
        assert_ne!(descendant, leader, "the descendant is a separate process");

        child.try_kill_process_group().expect("group kill");
        let status = child.child.wait().await.expect("wait");
        assert!(!status.success());
        // The descendant holds stdout's write end, so EOF proves it died with the group.
        let mut rest = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut rest),
        )
        .await
        .expect("the descendant was killed with its group")
        .expect("read stdout");
        child
            .try_kill_process_group()
            .expect("killing an exited group is not an error");
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_try_kill_process_group_terminates_live_child_and_reports_unavailability() {
        let (root, worktree, sock_dir) = fixture();
        let launched = spawn_for_platform(
            WorkerPlatform::Windows,
            &ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
            &spec(&worktree, &sock_dir),
            OsStr::new("ping"),
            &["-n", "30", "127.0.0.1"],
            SpawnIo::piped(),
        )
        .expect("launch");
        let mut child = launched.ready_async().await.expect("ready");
        assert!(
            matches!(child.child.try_wait(), Ok(None)),
            "child must be live before kill"
        );
        let error = child
            .try_kill_process_group()
            .expect_err("group teardown is unavailable on Windows");
        assert!(
            matches!(&error, ContainmentError::ContainmentUnavailable { reason } if reason.contains("Windows") && reason.contains("Job Object")),
            "{error}"
        );
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.child.wait())
            .await
            .expect("the live child exited within 5 s")
            .expect("wait");
        assert_eq!(status.code(), Some(WINDOWS_TERMINATE_EXIT_CODE as i32));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn windows_group_kill_reports_typed_unavailability() {
        let error = windows_group_kill_unsupported();
        assert!(
            matches!(&error, ContainmentError::ContainmentUnavailable { reason } if reason.contains("direct child process only")),
            "{error}"
        );
    }

    fn spec_with_token_fd(worktree: &Path, sock_dir: &Path) -> WorkerSandboxSpec {
        let spec = spec(worktree, sock_dir);
        #[cfg(target_os = "linux")]
        {
            spec.with_agent_token_fd(seal_agent_token("bearer-token").expect("seal"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            spec.with_agent_token_fd(test_handle())
        }
    }

    #[cfg(unix)]
    fn test_handle() -> OwnedHandle {
        let (reader, _writer) = std::io::pipe().expect("pipe");
        reader.into()
    }

    #[cfg(not(unix))]
    fn test_handle() -> OwnedHandle {
        OwnedHandle::default()
    }
}

#[cfg(all(test, unix, not(target_os = "linux")))]
mod non_linux_tests {
    use super::*;

    #[test]
    fn local_trust_token_travels_in_direct_env_and_fds_fail_clearly() {
        let spec = WorkerSandboxSpec::new("agent-w1", "/tmp", "/tmp/agent-sockets/agent-w1")
            .with_agent_bearer_token("bearer-0123456789");
        let token = uncontained_token(&spec)
            .expect("string token")
            .expect("token");
        assert_eq!(token.as_str(), "bearer-0123456789");
        let fd_spec = WorkerSandboxSpec::new("agent-w1", "/tmp", "/tmp/agent-sockets/agent-w1")
            .with_agent_token_fd(
                rustix::fs::open(
                    "/dev/null",
                    rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                )
                .expect("open"),
            );
        assert!(matches!(
            uncontained_token(&fd_spec),
            Err(ContainmentError::ContainmentUnavailable { .. })
        ));
    }
}
