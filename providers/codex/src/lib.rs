//! `codex app-server`: one bubblewrap-contained host per (account, agent), driven over its WebSocket-over-UDS control socket.

mod adapter;
mod bindings;
mod events;
mod host;
mod launched;
mod launcher;
mod lifecycle;
mod models;
mod own_work;
pub mod provider;
mod session;
/// The byte stream under the control socket; `codex app-server --listen` only serves unix sockets.
mod transport;
mod turns;

pub use events::codex_disabled_features;
pub use host::CodexHost;
pub use launcher::CodexLauncher;
pub use session::{CODEX_API_BASE, CodexAppServer};

use bindings::Bindings;
use events::{TurnStatus, apply, rejection_signal, turn_outcome, turn_signal, turn_status};
#[cfg(all(test, unix))]
use events::{changed_lines, provider_signal, retry_hint};
use host::{HostRecord, PinnedHome, unbind_over_teardown_conn, write_durably};
use launched::{checkout_mounts, host_start};
use lifecycle::report_retired;
use own_work::Unclaimed;
#[cfg(all(test, unix))]
use session::{Book, thread_config};
use session::{Core, Delivered, Session};
#[cfg(all(test, unix))]
use transport::ws;
use transport::{ClaimOrigin, Conn, Inbound, Inbox, Ingress, RpcError};
use turns::{LiveTurn, Shown, ack_id, cancel_requested, deliver, find_turn, pump, settle, settled};

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_containment::containment::{
    ContainmentError, ContainmentMode, ContainmentPolicy, ENV_AGENT_TOKEN, ENV_MCP_SOCK,
    NetworkMode, SpawnIo, WorkerSandboxSpec, agent_home_dir, ensure_agent_home_dir,
    ensure_agent_socket_dir, is_os_ro_mounted, spawn_contained,
};
use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind};
use akort_daemon_kernel::usage::{CallUsage, CommandSample, SampleSession, UsageSample};
use akort_providers::Observed;
use akort_providers::agent_endpoint::agent_mcp_endpoint;
use akort_providers::launch_env::{
    ENV_CHECKOUT_FENCE, ENV_CHECKOUT_RW_DIRS, ENV_FOLDERS_MANIFEST, checkout_rw_dirs,
    launch_folder_env,
};
use akort_providers::pool::role_is_read_only;
use akort_providers::pool::{
    AccountStamp, CancelOutcome, LaunchSpec, NotRun, PoolError, Prepared, ReattachRefused,
    Reattached, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    StrayProcess, TerminateOutcome, ToolCallEvent, ToolResultEvent, TurnAccepted, TurnAttempt,
    TurnObserver, TurnOutcome, TurnReconcile, TurnRequest, in_process_launch, terminate_verified,
};
use akort_providers::replay::render_replay;
use akort_providers::sandbox_launch::{contained_launch_error, refuse_hidden_program};
use akort_providers::shared_host::{
    DurableBinding, HostBinding, HostInstance, HostLauncher, HostLookup, HostProof, Retired,
    SharedHostSupervisor, StartedHost, UnbindProof, terminate_detached,
};
use akort_providers::shim::{EGRESS_SOCKET_FILE, McpBridge};

const SOCKET_FILE: &str = "app.sock";
const HOST_FILE: &str = "host.json";
const LOG_FILE: &str = "app-server.log";
const BINDINGS_DIR: &str = "bindings";
/// The tokens of every binding record written, beside [`BINDINGS_DIR`].
const BINDING_LIST: &str = "bindings.json";
/// Per-agent host instances live in `agent-home/<agent_id>/cx/<id>`, short so `app.sock` fits `sun_path`.
const HOSTS_DIR: &str = "cx";
const INSTANCE_ID_LEN: usize = 12;
const ENV_CODEX_HOME: &str = "CODEX_HOME";
/// Host OS paths bubblewrap already binds read-only; a program elsewhere is bound beside them.
/// `sockaddr_un.sun_path` holds 104 bytes on Apple platforms and 108 elsewhere, including the NUL.
#[cfg(target_vendor = "apple")]
const SUN_PATH_MAX: usize = 103;
#[cfg(not(target_vendor = "apple"))]
const SUN_PATH_MAX: usize = 107;
/// Events for turns this daemon never claimed (e.g. started before a restart) are kept only this deep.
const ORPHAN_EVENTS_KEPT: usize = 512;
const MAX_FRAME_BYTES: u64 = 64 * 1024 * 1024;

/// Launch settings for the per-agent `codex app-server` host, contained unless the policy explicitly allows otherwise.
#[derive(Debug, Clone)]
pub struct CodexConfig {
    pub binary: PathBuf,
    /// Per-instance directories (control socket, binding records, log) live here and must outlive akortd.
    pub state_dir: PathBuf,
    /// Extra environment for the host, e.g. `CODEX_HOME` to isolate one account's codex state.
    pub env: BTreeMap<String, String>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
    /// Oldest app-server version verified to implement `turn/steer`; `None` keeps steering unsupported.
    pub steer_since: Option<Version>,
    /// Notification bytes queued per session before the socket reader stops reading.
    pub ingress_bytes: usize,
    /// Bytes a session may queue past `ingress_bytes` while a request awaits its reply; beyond it the connection is dropped.
    pub ingress_spill_bytes: usize,
    /// How long a closed control socket may wait for its host process to be seen exiting.
    pub exit_grace: Duration,
    pub containment: ContainmentPolicy,
    /// The stdio MCP server every thread gets as `mcp_servers.akort`; the agent's `mcp.sock` is appended to `args`.
    pub mcp_bridge: Option<McpBridge>,
    /// Route traffic through `agent-sockets/<agent_id>/egress.sock`; otherwise the host is offline.
    pub egress_proxy: bool,
    /// The `akort-mcp-bridge` binary that runs the in-sandbox egress forwarder; `egress_proxy` refuses launches without it.
    pub bridge_path: Option<PathBuf>,
    /// Daemon state dir owning `agent-home/` and `agent-sockets/`; derived from `state_dir` when unset.
    pub daemon_state_dir: Option<PathBuf>,
    /// Optional `akort-shim` binary for Inherit-mode host supervision (Unix only).
    pub shim_binary: Option<PathBuf>,
    /// Explicit `PATH` for non-Linux binary resolution and child environment.
    pub search_path: Option<OsString>,
}

/// An app-server `major.minor.patch`, taken from the `userAgent` its `initialize` answers with.
pub type Version = (u64, u64, u64);

impl Default for CodexConfig {
    fn default() -> Self {
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
            .unwrap_or_else(std::env::temp_dir);
        Self {
            binary: PathBuf::from("codex"),
            state_dir: state_root.join("akort/codex"),
            env: BTreeMap::new(),
            startup_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
            steer_since: Some((0, 177, 3)),
            ingress_bytes: 4 * 1024 * 1024,
            ingress_spill_bytes: 32 * 1024 * 1024,
            exit_grace: Duration::from_secs(2),
            containment: ContainmentPolicy::new(),
            mcp_bridge: None,
            egress_proxy: false,
            bridge_path: None,
            daemon_state_dir: None,
            shim_binary: None,
            search_path: None,
        }
    }
}

impl CodexConfig {
    fn ingress(&self) -> Ingress {
        Ingress {
            soft: self.ingress_bytes,
            spill: self.ingress_spill_bytes.max(self.ingress_bytes),
        }
    }

    fn daemon_state(&self) -> PathBuf {
        match &self.daemon_state_dir {
            Some(dir) => std::path::absolute(dir).unwrap_or_else(|_| dir.clone()),
            None => daemon_state_dir(&self.state_dir),
        }
    }
}

/// The supervisor slot of one agent's host on one account: a contained host serves exactly one agent.
fn host_slot(account_key: &str, agent_id: &str) -> String {
    json!([account_key, agent_id]).to_string()
}

fn launch_error(error: ContainmentError) -> PoolError {
    contained_launch_error("codex", error)
}

/// `path` with its parent resolved, as bubblewrap binds a socket at its canonical path.
fn canonical_socket(path: &Path) -> PathBuf {
    match (path.parent().map(std::fs::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// `program` as a canonical path, searching the daemon's `PATH` for a bare name.
fn resolve_program(program: &Path) -> Option<PathBuf> {
    let bare = program.components().count() == 1 && !program.is_absolute();
    let found = match bare {
        false => program.to_path_buf(),
        true => std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())?,
    };
    std::fs::canonicalize(found).ok()
}

fn bridge_args(bridge: &McpBridge, endpoint: &Path) -> Vec<String> {
    let mut args = bridge.args.clone();
    args.push(endpoint.to_string_lossy().into_owned());
    args
}

/// Whether `home` is a state-dir mount containment grants writable: inside the agent's home, or exactly `accounts/codex/<id>`.
fn state_owned_home(daemon_state: &Path, agent_id: &str, home: &Path) -> bool {
    let (Ok(state), Ok(home)) = (
        std::fs::canonicalize(daemon_state),
        std::fs::canonicalize(home),
    ) else {
        return false;
    };
    if agent_home_dir(&state, agent_id).is_ok_and(|agent_home| home.starts_with(agent_home)) {
        return true;
    }
    let Ok(rest) = home.strip_prefix(&state) else {
        return false;
    };
    let parts: Vec<&OsStr> = rest.iter().collect();
    matches!(parts.as_slice(), [root, provider, _] if *root == "accounts" && *provider == "codex")
}

/// What a per-agent host is started with: one agent, one worktree, one `mcp.sock`.
#[derive(Clone)]
struct HostContext {
    account_key: String,
    agent_id: String,
    /// Worktree, checkout variables and account numbers, compared with every later launch.
    start: LaunchSpec,
    rw_dirs: Vec<PathBuf>,
    mcp_sock: Option<PathBuf>,
    bearer: Option<Zeroizing<String>>,
    folder_env: BTreeMap<String, String>,
}

/// The daemon state dir owning `$STATE_DIR/accounts`: production roots `codex` state at `state_dir/codex`.
fn daemon_state_dir(config_state_dir: &Path) -> PathBuf {
    let abs =
        std::path::absolute(config_state_dir).unwrap_or_else(|_| config_state_dir.to_path_buf());
    if abs.file_name() == Some(OsStr::new("codex")) {
        abs.parent().unwrap_or(&abs).to_path_buf()
    } else {
        abs
    }
}

/// Isolated per-instance fallback home `<socket_dir>.home` beside the socket dir, never the live `~/.codex`.
fn fallback_codex_home(socket_dir: &Path) -> Result<PathBuf, std::io::Error> {
    let socket_dir = std::path::absolute(socket_dir)?;
    let mut name = socket_dir.file_name().unwrap_or_default().to_os_string();
    name.push(".home");
    Ok(socket_dir.with_file_name(name))
}

/// Creates a missing isolated CLI home without following symlinks, 0700 at every created level.
fn create_isolated_home(config_state_dir: &Path, home: &Path) -> Result<(), PoolError> {
    let refused = |error: String| PoolError::LaunchRefused(format!("codex: {error}"));
    let abs_state = std::path::absolute(config_state_dir)
        .map_err(|error| refused(format!("state_dir {}: {error}", config_state_dir.display())))?;
    if let Ok(relative) = home.strip_prefix(&abs_state)
        && !relative.as_os_str().is_empty()
    {
        let components: Option<Vec<&OsStr>> = relative
            .components()
            .map(|component| match component {
                std::path::Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        if let Some(components) = components {
            akort_daemon_containment::containment::open_private_dir_chain(
                &abs_state,
                &components,
                akort_daemon_containment::containment::DirChainMode::CreateStrictPrivate,
            )
            .map_err(|error| refused(format!("{}: {error}", home.display())))?;
            return Ok(());
        }
    }
    if let Some(parent) = home.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| PoolError::Launch(format!("codex: {}: {error}", parent.display())))?;
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(home)
        .map_err(|error| PoolError::Launch(format!("codex: {}: {error}", home.display())))
}

/// The version in a `name/1.2.3 (...)` user agent; absent components count as 0.
fn agent_version(user_agent: &str) -> Option<Version> {
    let version = user_agent.split_whitespace().find_map(|token| {
        token
            .split_once('/')
            .map(|(_, version)| version)
            .filter(|version| version.starts_with(|c: char| c.is_ascii_digit()))
    })?;
    let numeric = version
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    let parts = numeric
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let part = |index: usize| parts.get(index).copied().unwrap_or(0);
    Some((part(0), part(1), part(2)))
}

/// The `unix://` URI `codex app-server --listen` takes.
fn socket_uri(path: &Path) -> String {
    format!("unix://{}", path.display())
}

/// The control channel URI akortd persists: the listen URI plus the instance id naming its daemon-private dir.
fn host_uri(socket: &Path, instance_id: &str) -> String {
    format!("{}#{instance_id}", socket_uri(socket))
}

fn socket_path(uri: &str) -> Option<PathBuf> {
    uri.strip_prefix("unix://")
        .filter(|path| path.starts_with('/'))
        .map(PathBuf::from)
}

/// The sandbox-visible socket dir's name for `instance_id`, short so `app.sock` fits `sun_path`.
fn short_id(instance_id: &str) -> &str {
    let start = instance_id.len().saturating_sub(INSTANCE_ID_LEN);
    instance_id.get(start..).unwrap_or(instance_id)
}

/// Where a host listens and where akortd keeps its records.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostAddress {
    socket: PathBuf,
    instance_id: String,
}

impl HostAddress {
    /// `unix://<agent-home>/<agent>/cx/<short_id>/app.sock#<instance_id>`.
    fn parse(uri: &str) -> Option<Self> {
        let (base, id) = uri.rsplit_once('#')?;
        let socket = socket_path(base)?;
        let normalized = socket.components().all(|component| {
            matches!(
                component,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        });
        let dir = socket.parent()?;
        if !normalized || socket.file_name()? != SOCKET_FILE {
            return None;
        }
        let valid = !id.is_empty()
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && dir.file_name()? == short_id(id)
            && dir.parent()?.file_name()? == HOSTS_DIR;
        valid.then(|| Self {
            socket: socket.clone(),
            instance_id: id.to_owned(),
        })
    }

    /// The sandbox-visible dir holding only the socket (and whatever the host itself writes there).
    fn socket_dir(&self) -> &Path {
        self.socket.parent().unwrap_or(&self.socket)
    }
}

/// A located host: its address and the daemon-private dir with `host.json`, `bindings/` and the log.
#[derive(Debug, Clone)]
struct HostDirs {
    address: HostAddress,
    meta: PathBuf,
}

/// The `threadSource` a session is created with, so a fresh daemon can find it by bind token.
fn bind_tag(session_bind_token: &str) -> String {
    format!("akort:{session_bind_token}")
}

fn binding_file(session_bind_token: &str) -> String {
    let safe: String = session_bind_token
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.json")
}

fn str_at<'v>(value: &'v Value, pointer: &str) -> Option<&'v str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn u64_at(value: &Value, pointer: &str) -> u64 {
    value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

#[cfg(all(test, not(unix)))]
mod non_unix_tests {
    use super::*;

    #[tokio::test]
    async fn prepare_is_unsupported_without_a_unix_control_socket() {
        let app = CodexAppServer::new(Arc::new(ProcfsHost), CodexConfig::default());
        let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
        let prepared = app.prepare(&key, &LaunchSpec::default()).await;
        assert!(
            matches!(prepared, Err(PoolError::Unsupported(_))),
            "{prepared:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod test_support;

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod tool_result_tests;

#[cfg(all(test, target_os = "linux"))]
mod live_session_tests;

#[cfg(all(test, unix))]
mod tests_e2e;
