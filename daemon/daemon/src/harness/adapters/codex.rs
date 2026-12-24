//! `codex app-server`: one bubblewrap-contained host per (account, agent), driven over its WebSocket-over-UDS control socket.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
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

use super::Observed;
use super::claude::{EGRESS_SOCKET_FILE, McpBridge};
use super::replay::render_replay;
use super::shared_host::{
    DurableBinding, HostBinding, HostInstance, HostLauncher, HostLookup, HostProof,
    SharedHostSupervisor, StartedHost, UnbindProof, terminate_detached,
};
use crate::Io;
use crate::authz::CanonicalRole;
use crate::containment::{
    ContainmentError, ContainmentMode, ContainmentPolicy, ENV_AGENT_TOKEN, ENV_MCP_SOCK,
    NetworkMode, SpawnIo, WorkerSandboxSpec, agent_home_dir, ensure_agent_home_dir,
    ensure_agent_socket_dir, spawn_contained,
};
use crate::harness::agent_sockets::agent_mcp_endpoint;
use crate::harness::pool::role_is_read_only;
use crate::harness::pool::{
    CancelOutcome, LaunchSpec, PoolError, Prepared, ReattachRefused, Reattached, RuntimeAdapter,
    RuntimeClass, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, ToolCallEvent,
    TurnAccepted, TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile, TurnRequest,
    in_process_launch, terminate_verified,
};
use crate::harness::workspace::{ENV_FOLDERS_MANIFEST, launch_folder_env};
use crate::harness::{ProviderSignal, QuotaWindowKind};
use crate::mcp::advisories::{CallUsage, CommandSample, SampleSession, UsageSample};
use crate::process::{Liveness, ProcessHost, ProcfsHost};

const SOCKET_FILE: &str = "app.sock";
const HOST_FILE: &str = "host.json";
const LOG_FILE: &str = "app-server.log";
const BINDINGS_DIR: &str = "bindings";
/// Per-agent host instances live in `agent-home/<agent_id>/cx/<id>`, short so `app.sock` fits `sun_path`.
const HOSTS_DIR: &str = "cx";
const INSTANCE_ID_LEN: usize = 12;
const ENV_CODEX_HOME: &str = "CODEX_HOME";
/// Host OS paths bubblewrap already binds read-only; a program elsewhere is bound beside them.
const SYSTEM_RO_ROOTS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/nix/store"];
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

/// Refusals no retry can fix (bad config, missing or unexecutable binary, no containment) vs transient failures.
fn launch_error(error: ContainmentError) -> PoolError {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    let permanent = match &error {
        ContainmentError::ContainmentUnavailable { .. } => true,
        ContainmentError::Io(io) => matches!(io.kind(), NotFound | PermissionDenied),
        _ => false,
    };
    let message = format!("codex: {error}");
    match permanent {
        true => PoolError::LaunchRefused(message),
        false => PoolError::Launch(message),
    }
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

/// A program outside the OS paths the sandbox already binds, which must be bound to be executable inside it.
fn unbound_program(program: &Path) -> Option<PathBuf> {
    let program = resolve_program(program)?;
    let bound = SYSTEM_RO_ROOTS.iter().any(|root| program.starts_with(root));
    (!bound).then_some(program)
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
    worktree: PathBuf,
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
            crate::containment::open_private_dir_chain(
                &abs_state,
                &components,
                crate::containment::DirChainMode::CreateStrictPrivate,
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
    /// `None` for a pre-containment host, whose records sit beside its socket in `state_dir/<id>`.
    instance_id: Option<String>,
}

impl HostAddress {
    /// `unix://<agent-home>/<agent>/cx/<short_id>/app.sock#<instance_id>`, or a pre-containment `unix://<dir>/app.sock`.
    fn parse(uri: &str) -> Option<Self> {
        let (base, instance_id) = match uri.rsplit_once('#') {
            Some((base, id)) => (base, Some(id)),
            None => (uri, None),
        };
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
        let Some(id) = instance_id else {
            return Some(Self {
                socket,
                instance_id: None,
            });
        };
        let valid = !id.is_empty()
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && dir.file_name()? == short_id(id)
            && dir.parent()?.file_name()? == HOSTS_DIR;
        valid.then(|| Self {
            socket: socket.clone(),
            instance_id: Some(id.to_owned()),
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

/// The byte stream under the control socket; `codex app-server --listen` only serves unix sockets.
mod transport {
    use std::path::Path;

    use crate::harness::pool::PoolError;

    #[cfg(unix)]
    pub(super) type Reader = tokio::net::unix::OwnedReadHalf;
    #[cfg(unix)]
    pub(super) type Writer = tokio::net::unix::OwnedWriteHalf;

    #[cfg(unix)]
    pub(super) async fn connect(socket: &Path) -> std::io::Result<(Reader, Writer)> {
        Ok(tokio::net::UnixStream::connect(socket).await?.into_split())
    }

    #[cfg(unix)]
    pub(super) fn supported() -> Result<(), PoolError> {
        Ok(())
    }

    #[cfg(not(unix))]
    pub(super) type Reader = tokio::io::Empty;
    #[cfg(not(unix))]
    pub(super) type Writer = tokio::io::Sink;

    #[cfg(not(unix))]
    pub(super) async fn connect(_socket: &Path) -> std::io::Result<(Reader, Writer)> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "codex: app-server control socket requires a unix host",
        ))
    }

    #[cfg(not(unix))]
    pub(super) fn supported() -> Result<(), PoolError> {
        Err(PoolError::Unsupported(
            "codex: app-server control socket needs a unix host",
        ))
    }
}

/// Minimal RFC 6455 client framing: the codex control socket upgrades to WebSocket before JSON-RPC.
mod ws {
    use super::*;

    pub(super) const OP_CONTINUATION: u8 = 0x0;
    pub(super) const OP_TEXT: u8 = 0x1;
    pub(super) const OP_BINARY: u8 = 0x2;
    pub(super) const OP_CLOSE: u8 = 0x8;
    pub(super) const OP_PING: u8 = 0x9;
    pub(super) const OP_PONG: u8 = 0xA;

    pub(super) enum Message {
        Text(String),
        Ping(Vec<u8>),
        Close,
    }

    fn invalid(detail: impl Into<String>) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, detail.into())
    }

    /// Upgrades the connection; returns the buffered read half positioned at the first frame.
    pub(super) async fn handshake(
        read: transport::Reader,
        mut write: transport::Writer,
    ) -> std::io::Result<(BufReader<transport::Reader>, transport::Writer)> {
        let key = base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 16]>());
        let request = format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        write.write_all(request.as_bytes()).await?;
        let mut reader = BufReader::new(read);
        let mut status = String::new();
        reader.read_line(&mut status).await?;
        if !status.starts_with("HTTP/1.1 101") {
            return Err(invalid(format!("upgrade refused: {}", status.trim())));
        }
        let mut header_bytes = 0;
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await?;
            header_bytes += read;
            if read == 0 || header_bytes > 16 * 1024 {
                return Err(invalid("truncated or oversized upgrade response"));
            }
            if line == "\r\n" {
                return Ok((reader, write));
            }
        }
    }

    /// One client frame; RFC 6455 requires client frames to be masked.
    pub(super) fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        match payload.len() {
            len @ 0..=125 => frame.push(0x80 | len as u8),
            len @ 126..=0xFFFF => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        let mask = rand::random::<[u8; 4]>();
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        frame
    }

    /// The next complete message, reassembling fragments and skipping pongs.
    /// No frame, and no message reassembled from fragments, may exceed `max_message` bytes.
    pub(super) async fn read_message<R: AsyncBufRead + Unpin>(
        reader: &mut R,
        max_message: u64,
    ) -> std::io::Result<Message> {
        let mut assembled: Option<Vec<u8>> = None;
        loop {
            let mut head = [0u8; 2];
            reader.read_exact(&mut head).await?;
            let fin = head[0] & 0x80 != 0;
            let opcode = head[0] & 0x0F;
            let masked = head[1] & 0x80 != 0;
            let len = match head[1] & 0x7F {
                126 => u64::from(reader.read_u16().await?),
                127 => reader.read_u64().await?,
                len => u64::from(len),
            };
            let held = assembled.as_ref().map_or(0, |buffer| buffer.len() as u64);
            if len.saturating_add(held) > max_message {
                return Err(invalid(format!(
                    "message of {} bytes exceeds the {max_message} byte bound",
                    len.saturating_add(held)
                )));
            }
            let mut mask = [0u8; 4];
            if masked {
                reader.read_exact(&mut mask).await?;
            }
            let mut payload = vec![0u8; len as usize];
            reader.read_exact(&mut payload).await?;
            if masked {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
            }
            match opcode {
                OP_PING => return Ok(Message::Ping(payload)),
                OP_PONG => continue,
                OP_CLOSE => return Ok(Message::Close),
                OP_TEXT | OP_BINARY if assembled.is_none() => assembled = Some(payload),
                OP_CONTINUATION if assembled.is_some() => {
                    if let Some(buffer) = assembled.as_mut() {
                        buffer.extend_from_slice(&payload);
                    }
                }
                other => return Err(invalid(format!("unexpected opcode {other:#x}"))),
            }
            if fin && let Some(bytes) = assembled.take() {
                return String::from_utf8(bytes)
                    .map(Message::Text)
                    .map_err(|_| invalid("non-UTF-8 text frame"));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RpcError {
    /// The request never left this daemon, so the host provably did not act on it.
    NotSent(String),
    /// The host answered with a JSON-RPC error `code`, `message` and structured `data`.
    Rejected(i64, String, Option<Value>),
    /// The request was sent but its answer was lost; the host may have acted on it.
    Lost(String),
}

/// JSON-RPC "invalid request" / "invalid params": the same request can never succeed.
fn invalid_request(code: i64) -> bool {
    matches!(code, -32600 | -32602)
}

impl RpcError {
    fn into_pool(self, method: &str) -> PoolError {
        match self {
            Self::Rejected(code, detail, _) if method == "thread/resume" => {
                PoolError::ResumeUnsupported(format!("codex thread/resume ({code}): {detail}"))
            }
            Self::Rejected(code, detail, _)
                if matches!(method, "turn/start" | "turn/interrupt" | "turn/steer")
                    && invalid_request(code) =>
            {
                PoolError::TurnRejected(format!("codex {method} ({code}): {detail}"))
            }
            Self::Rejected(code, detail, _) => {
                PoolError::Launch(format!("codex {method}: rejected ({code}): {detail}"))
            }
            Self::NotSent(detail) => {
                PoolError::Launch(format!("codex {method}: not sent: {detail}"))
            }
            Self::Lost(detail) => {
                PoolError::Launch(format!("codex {method}: outcome unknown: {detail}"))
            }
        }
    }
}

/// What a connection routes to the session that owns a thread, in arrival order.
enum Inbound {
    /// A notification and the bytes it occupied on the wire.
    Event(Value, usize),
    /// The daemon accepted `turn_id` for `attempt`; its earlier events were held until now.
    Claim(String, TurnAttempt),
    /// The stream ended; `remote` when the host closed it, not this daemon.
    Closed { reason: String, remote: bool },
}

#[derive(Default)]
struct InboxState {
    queue: VecDeque<(Inbound, usize)>,
    /// Bytes of queued events; control messages are not counted.
    bytes: usize,
    closed: bool,
}

/// A session's ordered ingress: events are bounded by bytes, control messages never wait.
struct Inbox {
    state: Mutex<InboxState>,
    ready: Notify,
    /// Wakes the socket reader when room frees up.
    space: Arc<Notify>,
}

impl Inbox {
    fn new(space: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(InboxState::default()),
            ready: Notify::new(),
            space,
        })
    }

    /// Queues a control message; `false` once closed.
    fn control(&self, message: Inbound) -> bool {
        let mut state = self.state.lock();
        if state.closed {
            return false;
        }
        state.queue.push_back((message, 0));
        drop(state);
        self.ready.notify_one();
        true
    }

    /// Queues an event of `size` bytes unless that would pass `limit`; hands it back when full.
    fn offer(&self, event: Inbound, size: usize, limit: usize) -> Result<(), Inbound> {
        let mut state = self.state.lock();
        if state.closed {
            return Ok(());
        }
        if state.bytes > 0 && state.bytes + size > limit {
            return Err(event);
        }
        state.bytes += size;
        state.queue.push_back((event, size));
        drop(state);
        self.ready.notify_one();
        Ok(())
    }

    fn try_recv(&self) -> Option<Inbound> {
        let mut state = self.state.lock();
        let (message, size) = state.queue.pop_front()?;
        state.bytes -= size;
        drop(state);
        if size > 0 {
            self.space.notify_waiters();
        }
        Some(message)
    }

    async fn recv(&self) -> Option<Inbound> {
        loop {
            let ready = self.ready.notified();
            if let Some(message) = self.try_recv() {
                return Some(message);
            }
            if self.state.lock().closed {
                return None;
            }
            ready.await;
        }
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.ready.notify_one();
        self.space.notify_waiters();
    }
}

#[derive(Default)]
struct ConnState {
    closed: Option<String>,
    pending: HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>,
    routes: HashMap<String, Arc<Inbox>>,
}

/// How much notification traffic a connection holds back before it stops reading its socket.
#[derive(Debug, Clone, Copy)]
struct Ingress {
    soft: usize,
    spill: usize,
}

/// One initialized JSON-RPC connection to a host; requests multiplex by id, notifications route by `threadId`.
struct Conn {
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    state: Mutex<ConnState>,
    next_id: AtomicU64,
    timeout: Duration,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    version: Mutex<Option<Version>>,
    ingress: Ingress,
    /// Set once the connection is closed: both socket halves stop and are dropped, so the host sees the end.
    halt: tokio::sync::watch::Sender<bool>,
    /// Signalled when queued events drain or a request starts waiting, so a blocked reader re-evaluates.
    space: Arc<Notify>,
}

impl Conn {
    async fn open(socket: &Path, timeout: Duration, ingress: Ingress) -> Result<Arc<Self>, String> {
        let (read, write) = transport::connect(socket)
            .await
            .map_err(|error| format!("connect {}: {error}", socket.display()))?;
        let (reader, writer) = tokio::time::timeout(timeout, ws::handshake(read, write))
            .await
            .map_err(|_| "websocket upgrade timed out".to_owned())?
            .map_err(|error| format!("websocket upgrade: {error}"))?;
        let (outbound, frames) = mpsc::unbounded_channel();
        let conn = Arc::new(Self {
            outbound,
            state: Mutex::new(ConnState::default()),
            next_id: AtomicU64::new(1),
            timeout,
            tasks: Mutex::new(Vec::new()),
            version: Mutex::new(None),
            ingress,
            halt: tokio::sync::watch::channel(false).0,
            space: Arc::new(Notify::new()),
        });
        let write = tokio::spawn(write_loop(writer, frames, conn.halt.subscribe()));
        let max_message = (ingress.spill as u64).clamp(1, MAX_FRAME_BYTES);
        let read = tokio::spawn(read_loop(
            Arc::downgrade(&conn),
            reader,
            conn.halt.subscribe(),
            max_message,
        ));
        conn.tasks.lock().extend([write, read]);
        let client_info = json!({
            "clientInfo": { "name": "akort", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": { "experimentalApi": false },
        });
        let initialized = conn
            .request("initialize", client_info)
            .await
            .map_err(|error| format!("initialize: {error:?}"))?;
        *conn.version.lock() = str_at(&initialized, "/userAgent").and_then(agent_version);
        conn.notify("initialized", Value::Null);
        Ok(conn)
    }

    fn version(&self) -> Option<Version> {
        *self.version.lock()
    }

    fn is_open(&self) -> bool {
        self.state.lock().closed.is_none()
    }

    fn send(&self, message: &Value) -> bool {
        let frame = ws::client_frame(ws::OP_TEXT, message.to_string().as_bytes());
        self.outbound.send(frame).is_ok()
    }

    fn notify(&self, method: &str, params: Value) {
        let mut message = json!({ "method": method });
        if !params.is_null() {
            message["params"] = params;
        }
        self.send(&message);
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        {
            let mut state = self.state.lock();
            if let Some(reason) = &state.closed {
                return Err(RpcError::NotSent(reason.clone()));
            }
            state.pending.insert(id, answer);
        }
        self.space.notify_waiters();
        if !self.send(&json!({ "id": id, "method": method, "params": params })) {
            self.state.lock().pending.remove(&id);
            return Err(RpcError::NotSent("connection writer stopped".into()));
        }
        match tokio::time::timeout(self.timeout, answered).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RpcError::Lost("connection dropped".into())),
            Err(_) => {
                self.state.lock().pending.remove(&id);
                Err(RpcError::Lost(format!("{method} timed out")))
            }
        }
    }

    /// Routes `thread_id`'s notifications to `route`; refuses on a closed connection.
    fn route(&self, thread_id: &str, route: Arc<Inbox>) -> bool {
        let mut state = self.state.lock();
        if state.closed.is_some() {
            return false;
        }
        state.routes.insert(thread_id.to_owned(), route);
        true
    }

    fn unroute(&self, thread_id: &str) -> Option<Arc<Inbox>> {
        self.state.lock().routes.remove(thread_id)
    }

    async fn dispatch(&self, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            tracing::debug!(%text, "unparsed codex message");
            return;
        };
        match (message.get("id"), message.get("method")) {
            (Some(id), Some(method)) => {
                tracing::warn!(%method, "codex server request refused; akort sessions run with approvalPolicy=never");
                self.send(&json!({
                    "id": id,
                    "error": { "code": -32601, "message": "akort does not serve codex server requests" },
                }));
            }
            (Some(id), None) => {
                let Some(answer) = id
                    .as_u64()
                    .and_then(|id| self.state.lock().pending.remove(&id))
                else {
                    return;
                };
                let result = match message.get("error") {
                    Some(error) => Err(RpcError::Rejected(
                        error.get("code").and_then(Value::as_i64).unwrap_or(0),
                        str_at(error, "/message").unwrap_or("error").to_owned(),
                        error.get("data").cloned(),
                    )),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = answer.send(result);
            }
            (None, Some(_)) => {
                let Some(thread_id) = str_at(&message, "/params/threadId") else {
                    return;
                };
                let route = self.state.lock().routes.get(thread_id).cloned();
                if let Some(route) = route {
                    self.enqueue(&route, Inbound::Event(message, text.len()), text.len())
                        .await;
                }
            }
            (None, None) => {}
        }
    }

    /// Queues one notification without ever starving replies: past the soft bound the reader waits for the
    /// session to drain, but while a request is pending it keeps reading (up to the spill bound) so the
    /// reply behind the burst can arrive. Past the spill bound the connection is dropped, never the event.
    async fn enqueue(&self, route: &Inbox, event: Inbound, size: usize) {
        let mut event = event;
        loop {
            let space = self.space.notified();
            let (spill, closed) = {
                let state = self.state.lock();
                (!state.pending.is_empty(), state.closed.is_some())
            };
            if closed {
                return;
            }
            let limit = match spill {
                true => self.ingress.spill,
                false => self.ingress.soft,
            };
            match route.offer(event, size, limit) {
                Ok(()) => return,
                Err(_) if spill => {
                    self.close("codex event ingress exceeded its bound");
                    return;
                }
                Err(held) => event = held,
            }
            space.await;
        }
    }

    /// Fails every pending request as lost and tells every routed session the connection is gone.
    fn close(&self, reason: &str) {
        let (pending, routes) = {
            let mut state = self.state.lock();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(reason.to_owned());
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.routes),
            )
        };
        self.halt.send_replace(true);
        for (_, answer) in pending {
            let _ = answer.send(Err(RpcError::Lost(reason.to_owned())));
        }
        for (_, route) in routes {
            route.control(Inbound::Closed {
                reason: reason.to_owned(),
                remote: true,
            });
        }
        self.space.notify_waiters();
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.close("codex connection dropped");
        for task in self.tasks.lock().drain(..) {
            task.abort();
        }
    }
}

async fn halted(halt: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = halt.wait_for(|halted| *halted).await;
}

async fn write_loop(
    mut writer: transport::Writer,
    mut frames: mpsc::UnboundedReceiver<Vec<u8>>,
    mut halt: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let frame = tokio::select! {
            biased;
            _ = halted(&mut halt) => break,
            frame = frames.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
        };
        // A write blocked on a peer that stopped reading must end with the connection too.
        let written = tokio::select! {
            biased;
            _ = halted(&mut halt) => break,
            written = writer.write_all(&frame) => written,
        };
        if written.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop(
    conn: Weak<Conn>,
    mut reader: BufReader<transport::Reader>,
    mut halt: tokio::sync::watch::Receiver<bool>,
    max_message: u64,
) {
    let reason = loop {
        let message = tokio::select! {
            biased;
            _ = halted(&mut halt) => return,
            message = ws::read_message(&mut reader, max_message) => message,
        };
        let Some(conn) = conn.upgrade() else {
            return;
        };
        match message {
            Ok(ws::Message::Text(text)) => conn.dispatch(&text).await,
            Ok(ws::Message::Ping(payload)) => {
                let _ = conn.outbound.send(ws::client_frame(ws::OP_PONG, &payload));
            }
            Ok(ws::Message::Close) => break "codex host closed its control socket".to_owned(),
            Err(error) => break format!("codex control socket: {error}"),
        }
    };
    if let Some(conn) = conn.upgrade() {
        conn.close(&reason);
    }
}

/// The host process identity, kept in the daemon-private instance dir so any daemon can stop it verifiably.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HostRecord {
    /// The control socket this host listens on; a URI naming another socket never matches this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    socket: Option<PathBuf>,
    pid: u32,
    start_identity: String,
    account_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_home: Option<PathBuf>,
    /// The one agent this host was started for; absent on hosts that predate per-agent containment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
    #[serde(default)]
    contained: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worktree: Option<PathBuf>,
}

impl HostRecord {
    fn slot(&self) -> String {
        match &self.agent_id {
            Some(agent_id) => host_slot(&self.account_key, agent_id),
            None => self.account_key.clone(),
        }
    }
}

/// A binding as recorded in the host's instance directory; `thread_id` is set once the session RPC returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BindingRecord {
    resume_attempt_id: String,
    session_gen: i64,
    session_bind_token: String,
    control_channel_uri: Option<String>,
    thread_id: Option<String>,
    /// Kept after an exact unbind as durable proof the binding was dropped.
    #[serde(default)]
    unbound: bool,
}

impl BindingRecord {
    fn binding(&self) -> SessionBinding {
        SessionBinding {
            resume_attempt_id: self.resume_attempt_id.clone(),
            session_gen: self.session_gen,
            session_bind_token: self.session_bind_token.clone(),
            control_channel_uri: self.control_channel_uri.clone(),
        }
    }
}

/// Writes `name` in the verified private `dir` via an exclusive no-follow temp file, rename and directory sync.
fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), PoolError> {
    crate::ipc::write_private_file(dir, name, bytes)
        .map(drop)
        .map_err(|error| PoolError::Launch(format!("codex: writing {name}: {error}")))
}

/// A live connection to one `codex app-server` instance and the daemon-private directory that records its bindings.
pub struct CodexHost {
    dirs: HostDirs,
    conn: Arc<Conn>,
    /// Runs inside bubblewrap, so codex's own sandbox would nest a user namespace the outer one forbids.
    contained: bool,
    /// The only tree a contained host can see; threads must stay inside it.
    worktree: Option<PathBuf>,
}

impl CodexHost {
    /// A connection used only to prove or write a teardown; it never opens threads.
    fn teardown(dirs: HostDirs, conn: Arc<Conn>) -> Self {
        Self {
            dirs,
            conn,
            contained: false,
            worktree: None,
        }
    }

    /// Refuses a thread whose cwd the host's sandbox does not bind.
    fn check_cwd(&self, cwd: &Path) -> Result<(), PoolError> {
        let Some(worktree) = &self.worktree else {
            return Ok(());
        };
        let inside = std::fs::canonicalize(cwd).is_ok_and(|cwd| cwd.starts_with(worktree));
        match inside {
            true => Ok(()),
            false => Err(PoolError::LaunchRefused(format!(
                "codex: cwd {} is outside the agent host's worktree {}",
                cwd.display(),
                worktree.display()
            ))),
        }
    }

    fn bindings_dir(&self) -> PathBuf {
        self.dirs.meta.join(BINDINGS_DIR)
    }

    fn read_record(&self, session_bind_token: &str) -> Result<Option<BindingRecord>, PoolError> {
        read_record(&self.bindings_dir().join(binding_file(session_bind_token)))
    }

    fn write_record(&self, record: &BindingRecord) -> Result<(), PoolError> {
        let bytes = serde_json::to_vec(record)
            .map_err(|error| PoolError::Launch(format!("codex: binding record: {error}")))?;
        write_durably(
            &self.bindings_dir(),
            &binding_file(&record.session_bind_token),
            &bytes,
        )
    }

    fn records(&self) -> Result<Vec<BindingRecord>, PoolError> {
        let entries = match std::fs::read_dir(self.bindings_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(PoolError::Launch(format!("codex: bindings: {error}"))),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let visible = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".json") && !name.starts_with('.'));
            if visible && let Some(record) = read_record(&path)? {
                records.push(record);
            }
        }
        Ok(records)
    }

    async fn lookup_binding(&self, binding: &SessionBinding) -> Result<HostLookup, PoolError> {
        let rpc = |error: RpcError| error.into_pool("lookup");
        let token = &binding.session_bind_token;
        let Some(mut record) = self.read_record(token)?.filter(|record| !record.unbound) else {
            return Ok(HostLookup::Unknown);
        };
        let loaded = self.loaded_threads().await.map_err(rpc)?;
        if let Some(thread_id) = &record.thread_id {
            return Ok(HostLookup::Held(HostBinding {
                binding: record.binding(),
                external_session_id: loaded.contains(thread_id).then(|| thread_id.clone()),
            }));
        }
        let confirmed: BTreeSet<String> = self
            .records()?
            .into_iter()
            .filter_map(|record| record.thread_id)
            .collect();
        let tag = bind_tag(token);
        let mut found = None;
        for thread_id in loaded.iter().filter(|id| !confirmed.contains(*id)) {
            let read = self
                .conn
                .request("thread/read", json!({ "threadId": thread_id }))
                .await
                .map_err(rpc)?;
            if str_at(&read, "/thread/threadSource") == Some(tag.as_str()) {
                found = Some(thread_id.clone());
                break;
            }
        }
        if let Some(thread_id) = &found {
            record.thread_id = Some(thread_id.clone());
            self.write_record(&record)?;
        }
        Ok(HostLookup::Held(HostBinding {
            binding: record.binding(),
            external_session_id: found,
        }))
    }

    async fn loaded_threads(&self) -> Result<BTreeSet<String>, RpcError> {
        let mut loaded = BTreeSet::new();
        let mut cursor = Value::Null;
        loop {
            let page = self
                .conn
                .request("thread/loaded/list", json!({ "cursor": cursor }))
                .await?;
            let ids = page
                .get("data")
                .and_then(Value::as_array)
                .and_then(|data| data.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                .ok_or_else(|| RpcError::Lost("malformed thread/loaded/list reply".into()))?;
            loaded.extend(ids.into_iter().map(str::to_owned));
            match page.get("nextCursor").filter(|next| !next.is_null()) {
                Some(next) => cursor = next.clone(),
                None => return Ok(loaded),
            }
        }
    }
}

/// Durably unbinds `binding` once the host on `host.conn` proves it holds `external_session_id`, then closes that
/// teardown-only connection; the host is never published into a supervisor.
async fn unbind_over_teardown_conn(
    host: CodexHost,
    binding: &SessionBinding,
    external_session_id: &str,
) -> Result<TerminateOutcome, PoolError> {
    let unproven = |detail: &str| {
        PoolError::BindingMismatch(format!(
            "codex: no host proof that binding {} is gone: {detail}",
            binding.session_bind_token
        ))
    };
    let outcome = match host.lookup_binding(binding).await {
        Ok(HostLookup::Held(held))
            if held.binding == *binding
                && held.external_session_id.as_deref() == Some(external_session_id) =>
        {
            match host.read_record(&binding.session_bind_token) {
                Ok(Some(current))
                    if current.binding() == *binding
                        && !current.unbound
                        && current
                            .thread_id
                            .as_deref()
                            .is_none_or(|thread_id| thread_id == external_session_id) =>
                {
                    host.write_record(&BindingRecord {
                        thread_id: Some(external_session_id.to_owned()),
                        unbound: true,
                        ..current
                    })
                    .map(|()| TerminateOutcome::Unbound)
                }
                Ok(_) => Err(unproven("the binding record changed during teardown")),
                Err(error) => Err(error),
            }
        }
        Ok(_) => Err(unproven("the host does not hold it")),
        Err(error) => Err(error),
    };
    host.conn.close("codex teardown-only connection");
    outcome
}

/// Owner-authorized retirement of one exact binding on an unverified pre-upgrade Codex host (one whose `host.json`
/// lacks a verified `CODEX_HOME`). Verifies `account_key`, the full `SessionBinding`, and `external_session_id`
/// before durably unbinding (never publishing the legacy host into any supervisor) or confirming host exit.
/// Generic mismatches on verified hosts are refused.
pub(crate) async fn retire_unverified_binding_for_owner(
    host: &dyn ProcessHost,
    key: &SessionKey,
    binding: &SessionBinding,
    external_session_id: &str,
) -> Result<TerminateOutcome, PoolError> {
    transport::supported()?;
    let mismatch = |detail: &str| {
        PoolError::BindingMismatch(format!("codex: {detail}; refusing legacy recovery"))
    };
    let Some(uri) = binding.control_channel_uri.as_deref() else {
        return Err(PoolError::Unverified(
            "codex: binding has no control channel".into(),
        ));
    };
    let Some(address) = HostAddress::parse(uri) else {
        return Err(PoolError::Unverified(format!(
            "codex: not a codex host URI: {uri}"
        )));
    };
    if address.instance_id.is_some() {
        return Err(mismatch("host has a verified CODEX_HOME"));
    }
    let dirs = HostDirs {
        meta: address.socket_dir().to_path_buf(),
        address,
    };
    let dir = dirs.meta.clone();
    let record = CodexLauncher::record_of(&dir)?;
    if record.codex_home.is_some() {
        return Err(mismatch("host has a verified CODEX_HOME"));
    }
    if record.account_key != key.account_key {
        return Err(mismatch("host belongs to a different account"));
    }
    let Some(stored) = read_record(
        &dir.join(BINDINGS_DIR)
            .join(binding_file(&binding.session_bind_token)),
    )?
    else {
        return Err(PoolError::Unverified(format!(
            "codex: no binding record for {} on {uri}",
            binding.session_bind_token
        )));
    };
    if stored.binding() != *binding {
        return Err(mismatch("the stored binding differs"));
    }
    if stored
        .thread_id
        .as_deref()
        .is_some_and(|thread_id| thread_id != external_session_id)
    {
        return Err(mismatch("the binding names another thread"));
    }
    if matches!(
        host.inspect(record.pid, &record.start_identity),
        Liveness::Exited | Liveness::Reused
    ) {
        return Ok(TerminateOutcome::NotRunning);
    }
    if stored.unbound {
        return Ok(TerminateOutcome::Unbound);
    }
    let conn = Conn::open(
        &dirs.address.socket,
        Duration::from_secs(30),
        CodexConfig::default().ingress(),
    )
    .await
    .map_err(|error| PoolError::Launch(format!("codex: {error}")))?;
    unbind_over_teardown_conn(
        CodexHost::teardown(dirs, conn),
        binding,
        external_session_id,
    )
    .await
}

fn read_record(path: &Path) -> Result<Option<BindingRecord>, PoolError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| PoolError::Launch(format!("codex: {}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PoolError::Launch(format!(
            "codex: {}: {error}",
            path.display()
        ))),
    }
}

/// An account's verified `CODEX_HOME`, pinned so one host never serves two homes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PinnedHome {
    /// Validated in `prepare` or left by an exited host; only `start` reuses it, `prepare` re-resolves it.
    Prepared(PathBuf),
    /// Backed by a running host process; demoted to `Prepared` once that process provably exited or was stopped.
    Live {
        home: PathBuf,
        pid: u32,
        start_identity: String,
    },
}

/// Starts one contained `codex app-server --listen unix://…` per agent, in its own process group.
pub struct CodexLauncher {
    config: CodexConfig,
    host: Arc<dyn ProcessHost>,
    /// Verified `CODEX_HOME` per host slot.
    account_homes: Mutex<HashMap<String, PinnedHome>>,
    /// Set by `prepare` before `ensure`, so `start` knows the one agent its sandbox holds.
    contexts: Mutex<HashMap<String, HostContext>>,
}

impl CodexLauncher {
    fn new(config: CodexConfig, host: Arc<dyn ProcessHost>) -> Self {
        Self {
            config,
            host,
            account_homes: Mutex::new(HashMap::new()),
            contexts: Mutex::new(HashMap::new()),
        }
    }

    /// The agent's `mcp.sock`, from the launch or its state-dir layout; `None` only when no bridge needs it and it is absent.
    fn mcp_sock(&self, key: &SessionKey, spec: &LaunchSpec) -> Result<Option<PathBuf>, PoolError> {
        let endpoint = match spec
            .env
            .get(ENV_MCP_SOCK)
            .map(|endpoint| endpoint.trim())
            .filter(|endpoint| !endpoint.is_empty())
        {
            Some(endpoint) => PathBuf::from(endpoint),
            None => PathBuf::from(agent_mcp_endpoint(
                &self.config.daemon_state(),
                &key.agent_id,
            )?),
        };
        let endpoint = canonical_socket(&endpoint);
        match (endpoint.exists(), &self.config.mcp_bridge) {
            (true, _) => Ok(Some(endpoint)),
            (false, None) => Ok(None),
            (false, Some(_)) => Err(PoolError::LaunchRefused(format!(
                "codex: agent MCP socket {} is missing; refusing an MCP-less host",
                endpoint.display()
            ))),
        }
    }

    fn host_context(&self, key: &SessionKey, spec: &LaunchSpec) -> Result<HostContext, PoolError> {
        Ok(HostContext {
            account_key: key.account_key.clone(),
            agent_id: key.agent_id.clone(),
            worktree: spec.cwd.clone(),
            mcp_sock: self.mcp_sock(key, spec)?,
            bearer: spec
                .env
                .get(ENV_AGENT_TOKEN)
                .map(|bearer| bearer.trim())
                .filter(|bearer| !bearer.is_empty())
                .map(|bearer| Zeroizing::new(bearer.to_owned())),
            folder_env: launch_folder_env(&spec.env),
        })
    }

    /// The `mcp_servers.akort` overrides a thread is opened with; `None` without a bridge, refused without a bearer.
    fn thread_mcp_config(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<Option<Value>, PoolError> {
        let Some(bridge) = &self.config.mcp_bridge else {
            return Ok(None);
        };
        let bearer = spec
            .env
            .get(ENV_AGENT_TOKEN)
            .map(|bearer| bearer.trim())
            .filter(|bearer| !bearer.is_empty())
            .ok_or_else(|| {
                PoolError::LaunchRefused(
                    "codex: launch carries no agent bearer; refusing an MCP-less session".into(),
                )
            })?;
        let endpoint = self.mcp_sock(key, spec)?.ok_or_else(|| {
            PoolError::LaunchRefused(
                "codex: no agent MCP socket; refusing an MCP-less session".into(),
            )
        })?;
        Ok(Some(json!({
            "mcp_servers.akort.command": bridge.command,
            "mcp_servers.akort.args": bridge_args(bridge, &endpoint),
            "mcp_servers.akort.env": { ENV_AGENT_TOKEN: bearer },
        })))
    }

    /// The bubblewrap spec of `context`'s host: its worktree, socket-only dir, `CODEX_HOME`, sockets and programs.
    /// The daemon-private instance dir is never part of it.
    fn sandbox(
        &self,
        context: &HostContext,
        daemon_state: &Path,
        socket_dir: &Path,
        codex_home: &Path,
    ) -> Result<WorkerSandboxSpec, PoolError> {
        let config = &self.config;
        let sock_dir =
            ensure_agent_socket_dir(daemon_state, &context.agent_id).map_err(launch_error)?;
        let codex_home = std::fs::canonicalize(codex_home).map_err(|error| {
            PoolError::Launch(format!("codex: {}: {error}", codex_home.display()))
        })?;
        let codex_home = codex_home.as_path();
        let mut sandbox = WorkerSandboxSpec::new(&context.agent_id, &context.worktree, &sock_dir)
            .with_allow_uncontained_local_workers(
                config.containment.allow_uncontained_local_workers,
            )
            .with_rw_path(socket_dir);
        if let Some(mcp_sock) = &context.mcp_sock {
            sandbox = sandbox.with_mcp_sock_path(mcp_sock);
        }
        match (config.egress_proxy, &config.bridge_path) {
            (true, None) => {
                return Err(PoolError::LaunchRefused(
                    "codex: egress proxy requires a bridge_path; refusing a launch without egress control"
                        .into(),
                ));
            }
            (true, Some(bridge)) => {
                sandbox = sandbox
                    .with_network_mode(NetworkMode::EgressProxy {
                        egress_sock_path: sock_dir.join(EGRESS_SOCKET_FILE),
                    })
                    .with_egress_forwarder(bridge);
            }
            (false, _) => {}
        }
        sandbox = match state_owned_home(daemon_state, &context.agent_id, codex_home) {
            true => sandbox.with_rw_path(codex_home),
            false => sandbox.with_allowed_rw_path(codex_home),
        };
        let bridge = config
            .mcp_bridge
            .as_ref()
            .map(|bridge| Path::new(&bridge.command));
        for program in [Some(config.binary.as_path()), bridge]
            .into_iter()
            .flatten()
        {
            if let Some(program) = unbound_program(program) {
                sandbox = sandbox.with_allowed_ro_path(program);
            }
        }
        for (name, value) in config.env.iter().chain(&context.folder_env) {
            if name != ENV_AGENT_TOKEN && name != ENV_CODEX_HOME {
                if name == ENV_FOLDERS_MANIFEST {
                    sandbox = sandbox.with_ro_state_file(value.clone());
                }
                sandbox = sandbox.with_extra_env(name.clone(), value.clone());
            }
        }
        if let Some(bearer) = &context.bearer {
            sandbox = sandbox.with_agent_bearer_token(bearer.as_str());
        }
        Ok(sandbox.with_extra_env(ENV_CODEX_HOME, codex_home.to_string_lossy()))
    }

    /// Locates `uri`'s host: a contained host's records are in `state_dir/<instance_id>`, a pre-containment host's
    /// beside its socket in `state_dir/<id>`; a URI elsewhere has no records akortd trusts.
    fn locate(&self, uri: &str) -> Result<HostDirs, PoolError> {
        let unknown = || PoolError::Launch(format!("codex: not a codex host URI: {uri}"));
        let address = HostAddress::parse(uri).ok_or_else(unknown)?;
        let state_dir = std::path::absolute(&self.config.state_dir).map_err(|error| {
            PoolError::Launch(format!(
                "codex: state_dir {}: {error}",
                self.config.state_dir.display()
            ))
        })?;
        let meta = match &address.instance_id {
            Some(instance_id) => state_dir.join(instance_id),
            None => {
                let dir = address.socket_dir();
                if dir.parent() != Some(state_dir.as_path()) {
                    return Err(unknown());
                }
                dir.to_path_buf()
            }
        };
        Ok(HostDirs { address, meta })
    }

    /// Refuses a socket dir that is not `agent-home/<agent_id>/cx/<id>` for the agent its record names.
    fn verify_host_dir(&self, dir: &Path, agent_id: &str) -> Result<(), PoolError> {
        let refused = || {
            PoolError::LaunchRefused(format!(
                "codex: host dir {} is not inside agent {agent_id}'s home",
                dir.display()
            ))
        };
        let hosts = agent_home_dir(&self.config.daemon_state(), agent_id)
            .map_err(|_| refused())?
            .join(HOSTS_DIR);
        let parent = dir.parent().map(std::fs::canonicalize);
        match (parent, std::fs::canonicalize(hosts)) {
            (Some(Ok(parent)), Ok(hosts)) if parent == hosts => Ok(()),
            _ => Err(refused()),
        }
    }

    /// `account_key`'s pin after demoting a `Live` pin whose host provably exited.
    fn current_pin(
        &self,
        homes: &mut HashMap<String, PinnedHome>,
        account_key: &str,
    ) -> Option<PinnedHome> {
        if let Some(PinnedHome::Live {
            home,
            pid,
            start_identity,
        }) = homes.get(account_key)
            && matches!(
                self.host.inspect(*pid, start_identity),
                Liveness::Exited | Liveness::Reused
            )
        {
            let home = PinnedHome::Prepared(home.clone());
            homes.insert(account_key.to_owned(), home);
        }
        homes.get(account_key).cloned()
    }

    /// Demotes `account_key`'s `Live` pin for exactly `pid` once that host is stopped.
    fn retire_pin(&self, account_key: &str, pid: u32) {
        let mut homes = self.account_homes.lock();
        if let Some(PinnedHome::Live {
            home, pid: live, ..
        }) = homes.get(account_key)
            && *live == pid
        {
            let home = PinnedHome::Prepared(home.clone());
            homes.insert(account_key.to_owned(), home);
        }
    }

    /// Drops `account_key`'s `Prepared` pin (`pid: None`) or its `Live` pin for exactly `pid`.
    fn unpin(&self, account_key: &str, pid: Option<u32>) {
        let mut homes = self.account_homes.lock();
        let matches = match (homes.get(account_key), pid) {
            (Some(PinnedHome::Prepared(_)), None) => true,
            (Some(PinnedHome::Live { pid: live, .. }), Some(pid)) => *live == pid,
            _ => false,
        };
        if matches {
            homes.remove(account_key);
        }
    }

    /// Refuses while `account_key`'s `Live` pin names a host not yet proven exited, so a start never overwrites it.
    fn refuse_live_pin(
        &self,
        homes: &mut HashMap<String, PinnedHome>,
        account_key: &str,
    ) -> Result<(), PoolError> {
        match self.current_pin(homes, account_key) {
            Some(PinnedHome::Live { .. }) => Err(PoolError::Launch(
                "codex: waiting for previous live-pinned host to exit".into(),
            )),
            Some(PinnedHome::Prepared(_)) | None => Ok(()),
        }
    }

    /// Pins `account_key` to the verified live host `record` unless another live host already holds the pin.
    fn pin_live(&self, record: &HostRecord, home: &Path) {
        let mut homes = self.account_homes.lock();
        let slot = record.slot();
        if !matches!(
            self.current_pin(&mut homes, &slot),
            Some(PinnedHome::Live { .. })
        ) {
            homes.insert(
                slot,
                PinnedHome::Live {
                    home: home.to_path_buf(),
                    pid: record.pid,
                    start_identity: record.start_identity.clone(),
                },
            );
        }
    }

    /// `account_key`'s verified home for the host in `slot`, pinned per slot so one host never serves two homes.
    fn resolve_and_verify_account_home(
        &self,
        account_key: &str,
        slot: &str,
        spec_env: Option<&BTreeMap<String, String>>,
        extra_path: Option<&Path>,
    ) -> Result<Option<PathBuf>, PoolError> {
        let env_homes: Vec<&str> = [
            self.config.env.get("HOME").map(String::as_str),
            spec_env.and_then(|env| env.get("HOME").map(String::as_str)),
        ]
        .into_iter()
        .flatten()
        .collect();
        let extra_user_homes: Vec<&Path> = env_homes.iter().map(|home| Path::new(*home)).collect();
        let refused = |reason: String| PoolError::LaunchRefused(format!("codex: {reason}"));
        let verify = |path: &Path| {
            crate::routing::accounts::verify_isolated_cli_home(path, &extra_user_homes)
                .map_err(refused)
        };
        let abs_state_dir = std::path::absolute(&self.config.state_dir).map_err(|error| {
            refused(format!(
                "state_dir {} does not resolve: {error}",
                self.config.state_dir.display()
            ))
        })?;
        verify(&abs_state_dir)?;
        if let Some(dir) = extra_path {
            let abs = std::path::absolute(dir).map_err(|error| {
                refused(format!(
                    "instance dir {} does not resolve: {error}",
                    dir.display()
                ))
            })?;
            verify(&abs)?;
        }

        let spec_home = spec_env.and_then(|env| env.get(ENV_CODEX_HOME));
        let cfg_home = self.config.env.get(ENV_CODEX_HOME);
        if let (Some(spec_home), Some(cfg_home)) = (spec_home, cfg_home)
            && spec_home != cfg_home
        {
            return Err(PoolError::LaunchRefused(
                "codex: launch spec CODEX_HOME conflicts with adapter config".into(),
            ));
        }
        let pinned = {
            let mut homes = self.account_homes.lock();
            self.current_pin(&mut homes, slot)
        };
        let pinned_home = match pinned {
            Some(PinnedHome::Live { home, .. }) => Some(home),
            Some(PinnedHome::Prepared(home)) if extra_path.is_some() => Some(home),
            Some(PinnedHome::Prepared(_)) | None => None,
        };
        let explicit = spec_home.or(cfg_home).map(PathBuf::from).or(pinned_home);

        let daemon_state = self.config.daemon_state();
        if std::fs::symlink_metadata(&daemon_state).is_err() {
            std::fs::create_dir_all(&daemon_state).map_err(|error| {
                refused(format!("state dir {}: {error}", daemon_state.display()))
            })?;
        }
        let resolved = crate::routing::accounts::resolve_and_verify_launch_home(
            &daemon_state,
            "codex",
            account_key,
            explicit.as_deref(),
            &extra_user_homes,
        )
        .map_err(refused)?;
        let effective_home = match resolved {
            Some(home) => Some(home),
            None => match extra_path {
                Some(socket_dir) => {
                    let fallback = fallback_codex_home(socket_dir).map_err(|error| {
                        refused(format!(
                            "instance dir {} does not resolve: {error}",
                            socket_dir.display()
                        ))
                    })?;
                    verify(&fallback)?;
                    Some(fallback)
                }
                None => None,
            },
        };
        if let Some(effective_home) = &effective_home {
            let mut homes = self.account_homes.lock();
            match self.current_pin(&mut homes, slot) {
                Some(PinnedHome::Live { home, .. }) if home != *effective_home => {
                    return Err(PoolError::LaunchRefused(
                        "codex: account host is already bound to a different CODEX_HOME".into(),
                    ));
                }
                Some(PinnedHome::Live { .. }) => {}
                Some(PinnedHome::Prepared(_)) | None if extra_path.is_none() => {
                    homes.insert(
                        slot.to_owned(),
                        PinnedHome::Prepared(effective_home.clone()),
                    );
                }
                Some(PinnedHome::Prepared(_)) | None => {}
            }
        }
        Ok(effective_home)
    }

    fn record_of(dir: &Path) -> Result<HostRecord, PoolError> {
        let bytes = std::fs::read(dir.join(HOST_FILE))
            .map_err(|error| PoolError::Unverified(format!("codex host record: {error}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|error| PoolError::Unverified(format!("codex host record: {error}")))
    }

    /// The record of the host at `dirs` that verifies for `expected`'s account and agent, or for its own record's when `None`.
    fn verify_reattach_dir(
        &self,
        dirs: &HostDirs,
        expected: Option<&SessionKey>,
    ) -> Result<HostRecord, PoolError> {
        let record = Self::record_of(&dirs.meta)?;
        if let Some(expected) = expected
            && record.account_key != expected.account_key
        {
            return Err(PoolError::LaunchRefused(
                "codex: host record belongs to a different account".into(),
            ));
        }
        let Some(recorded_home) = record.codex_home.clone() else {
            return Err(PoolError::LaunchRefused(
                "codex: host record has no verified CODEX_HOME".into(),
            ));
        };
        let Some(agent_id) = record.agent_id.as_deref() else {
            return Err(PoolError::LaunchRefused(
                "codex: host record predates per-agent containment".into(),
            ));
        };
        if expected.is_some_and(|expected| expected.agent_id != agent_id) {
            return Err(PoolError::LaunchRefused(
                "codex: host record belongs to a different agent".into(),
            ));
        }
        if dirs.address.instance_id.is_none()
            || record.socket.as_deref() != Some(dirs.address.socket.as_path())
        {
            return Err(PoolError::LaunchRefused(
                "codex: host record names another control socket".into(),
            ));
        }
        let socket_dir = dirs.address.socket_dir();
        self.verify_host_dir(socket_dir, agent_id)?;
        let expected_home = self
            .resolve_and_verify_account_home(
                &record.account_key,
                &record.slot(),
                None,
                Some(socket_dir),
            )?
            .ok_or_else(|| {
                PoolError::LaunchRefused("codex: failed to resolve isolated CODEX_HOME".into())
            })?;
        if recorded_home != expected_home {
            return Err(PoolError::LaunchRefused(
                "codex: host CODEX_HOME does not match the account's verified home".into(),
            ));
        }
        let extra_user_homes: Vec<&Path> = self
            .config
            .env
            .get("HOME")
            .map(|home| Path::new(home.as_str()))
            .into_iter()
            .collect();
        crate::routing::accounts::verify_isolated_cli_home(&recorded_home, &extra_user_homes)
            .map_err(|reason| PoolError::LaunchRefused(format!("codex: {reason}")))?;
        if self.host.inspect(record.pid, &record.start_identity) == Liveness::Alive {
            self.pin_live(&record, &recorded_home);
        }
        Ok(record)
    }

    fn host_exited(&self, record: &HostRecord) -> bool {
        matches!(
            self.host.inspect(record.pid, &record.start_identity),
            Liveness::Exited | Liveness::Reused
        )
    }

    /// For a host that fails reattach verification: whether `account_key`'s `binding` on it is provably gone, by the
    /// host's exit or the exact binding's durable unbind.
    fn legacy_binding_gone(&self, dir: &Path, account_key: &str, binding: &SessionBinding) -> bool {
        let Ok(record) = Self::record_of(dir) else {
            return false;
        };
        if record.account_key != account_key {
            return false;
        }
        let path = dir
            .join(BINDINGS_DIR)
            .join(binding_file(&binding.session_bind_token));
        self.host_exited(&record)
            || read_record(&path)
                .ok()
                .flatten()
                .is_some_and(|stored| stored.unbound && stored.binding() == *binding)
    }

    /// Detached teardown on a host that fails reattach verification: the exact binding is durably unbound over a
    /// teardown-only connection that is never published into the supervisor.
    async fn retire_detached_unverified_binding(
        &self,
        uri: &str,
        session_bind_token: &str,
        external_session_id: &str,
    ) -> Result<TerminateOutcome, PoolError> {
        transport::supported()?;
        let unproven = |detail: &str| {
            PoolError::BindingMismatch(format!(
                "codex: no host proof that binding {session_bind_token} is gone: {detail}"
            ))
        };
        let dirs = self.locate(uri)?;
        let record = Self::record_of(&dirs.meta)?;
        if self.host_exited(&record) {
            return Ok(TerminateOutcome::NotRunning);
        }
        let stored = read_record(
            &dirs
                .meta
                .join(BINDINGS_DIR)
                .join(binding_file(session_bind_token)),
        )?
        .filter(|stored| {
            stored.session_bind_token == session_bind_token
                && stored.control_channel_uri.as_deref() == Some(uri)
        })
        .ok_or_else(|| {
            PoolError::Unverified(format!(
                "codex: no binding record for {session_bind_token} on {uri}"
            ))
        })?;
        if stored
            .thread_id
            .as_deref()
            .is_some_and(|thread_id| thread_id != external_session_id)
        {
            return Err(unproven("the binding names another thread"));
        }
        if stored.unbound {
            return Ok(TerminateOutcome::Unbound);
        }
        let conn = Conn::open(
            &dirs.address.socket,
            self.config.request_timeout,
            self.config.ingress(),
        )
        .await
        .map_err(|error| PoolError::Launch(format!("codex: {error}")))?;
        unbind_over_teardown_conn(
            CodexHost::teardown(dirs, conn),
            &stored.binding(),
            external_session_id,
        )
        .await
    }

    fn signal(&self, record: &HostRecord) -> Result<TerminateOutcome, PoolError> {
        let leader = SessionLaunch {
            pid: Some(record.pid),
            start_identity: Some(record.start_identity.clone()),
            external_session_id: String::new(),
            control_channel_uri: None,
            session_bind_token: String::new(),
            process_group_token: None,
        };
        terminate_verified(self.host.as_ref(), &leader)
    }

    async fn await_ready(
        &self,
        dirs: &HostDirs,
        record: &HostRecord,
    ) -> Result<Arc<Conn>, PoolError> {
        let deadline = Instant::now() + self.config.startup_timeout;
        let mut delay = Duration::from_millis(10);
        loop {
            let last = match Conn::open(
                &dirs.address.socket,
                self.config.request_timeout,
                self.config.ingress(),
            )
            .await
            {
                Ok(conn) => return Ok(conn),
                Err(error) => error,
            };
            if self.host.inspect(record.pid, &record.start_identity) != Liveness::Alive {
                return Err(PoolError::Launch(format!(
                    "codex app-server exited before listening ({last}); see {}",
                    dirs.meta.join(LOG_FILE).display()
                )));
            }
            if Instant::now() >= deadline {
                return Err(PoolError::Launch(format!(
                    "codex app-server not ready after {:?}: {last}",
                    self.config.startup_timeout
                )));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(250));
        }
    }

    async fn start_host(
        &self,
        slot: &str,
        instance_id: &str,
    ) -> Result<StartedHost<CodexHost>, PoolError> {
        self.refuse_live_pin(&mut self.account_homes.lock(), slot)?;
        let context = self.contexts.lock().get(slot).cloned().ok_or_else(|| {
            PoolError::LaunchRefused(
                "codex: host slot has no launch context; refusing an unscoped host".into(),
            )
        })?;
        if self.config.egress_proxy && self.config.bridge_path.is_none() {
            return Err(PoolError::LaunchRefused(
                "codex: egress proxy requires a bridge_path; refusing a launch without egress control"
                    .into(),
            ));
        }
        let account_key = context.account_key.as_str();
        let daemon_state = self.config.daemon_state();
        let socket_dir = ensure_agent_home_dir(&daemon_state, &context.agent_id)
            .map_err(launch_error)?
            .join(HOSTS_DIR)
            .join(short_id(instance_id));
        let state_dir = std::path::absolute(&self.config.state_dir).map_err(|error| {
            PoolError::Launch(format!(
                "codex: state_dir {}: {error}",
                self.config.state_dir.display()
            ))
        })?;
        let meta = state_dir.join(instance_id);
        let codex_home = self
            .resolve_and_verify_account_home(account_key, slot, None, Some(&socket_dir))?
            .ok_or_else(|| {
                PoolError::LaunchRefused("codex: failed to resolve isolated CODEX_HOME".into())
            })?;
        let socket = socket_dir.join(SOCKET_FILE);
        if socket.as_os_str().len() > SUN_PATH_MAX {
            return Err(PoolError::LaunchRefused(format!(
                "codex: control socket path {} exceeds {SUN_PATH_MAX} bytes",
                socket.display()
            )));
        }
        let uri = host_uri(&socket, instance_id);
        let dirs = HostAddress::parse(&uri)
            .map(|address| HostDirs { address, meta })
            .ok_or_else(|| {
                PoolError::LaunchRefused(format!("codex: instance id {instance_id:?} is invalid"))
            })?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        for dir in [&socket_dir, &dirs.meta.join(BINDINGS_DIR)] {
            builder
                .create(dir)
                .map_err(|error| PoolError::Launch(format!("codex: {}: {error}", dir.display())))?;
        }
        if std::fs::symlink_metadata(&codex_home).is_err() {
            create_isolated_home(&daemon_state, &codex_home)?;
        }
        let extra_user_homes: Vec<&Path> = self
            .config
            .env
            .get("HOME")
            .map(|home| Path::new(home.as_str()))
            .into_iter()
            .collect();
        crate::routing::accounts::verify_isolated_cli_home(&codex_home, &extra_user_homes)
            .map_err(|reason| PoolError::LaunchRefused(format!("codex: {reason}")))?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dirs.meta.join(LOG_FILE))
            .map_err(|error| PoolError::Launch(format!("codex: opening log: {error}")))?;
        let log_err = log
            .try_clone()
            .map_err(|error| PoolError::Launch(format!("codex: opening log: {error}")))?;
        let mut args = vec![
            "app-server".to_owned(),
            "--listen".to_owned(),
            socket_uri(&socket),
        ];
        if let (Some(bridge), Some(endpoint)) = (&self.config.mcp_bridge, &context.mcp_sock) {
            args.extend([
                "-c".to_owned(),
                format!("mcp_servers.akort.command={}", json!(bridge.command)),
                "-c".to_owned(),
                format!(
                    "mcp_servers.akort.args={}",
                    json!(bridge_args(bridge, endpoint))
                ),
            ]);
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut sandbox = self.sandbox(&context, &daemon_state, &socket_dir, &codex_home)?;
        #[cfg(unix)]
        if let Some(shim_binary) = self.config.shim_binary.as_deref() {
            let supervisor = super::claude::inherit_shim_supervisor(
                shim_binary,
                &daemon_state,
                "codex",
                format!("codex:{}:{instance_id}", context.agent_id),
            )?;
            sandbox = sandbox.with_supervisor(supervisor);
        }
        let io = SpawnIo {
            stdin: Stdio::null(),
            stdout: log.into(),
            stderr: log_err.into(),
        };
        let launched = spawn_contained(
            &self.config.containment,
            &sandbox,
            &self.config.binary,
            &args,
            io,
        )
        .map_err(launch_error)?
        .ready_async()
        .await
        .map_err(launch_error)?;
        let identity = launched
            .child
            .id()
            .and_then(|pid| ProcfsHost::start_identity(pid).map(|identity| (pid, identity)));
        let Some((pid, start_identity)) = identity else {
            launched.kill_process_group();
            let mut child = launched.child;
            let _ = child.wait().await;
            return Err(PoolError::Launch(
                "codex: app-server has no verifiable identity".into(),
            ));
        };
        let record = HostRecord {
            socket: Some(socket),
            pid,
            start_identity,
            account_key: account_key.to_owned(),
            codex_home: Some(codex_home.clone()),
            agent_id: Some(context.agent_id.clone()),
            contained: launched.mode == ContainmentMode::Contained,
            worktree: std::fs::canonicalize(&context.worktree).ok(),
        };
        tracing::info!(agent_id = %context.agent_id, pid, mode = ?launched.mode, "codex app-server launched");
        let pinned = {
            let mut homes = self.account_homes.lock();
            self.refuse_live_pin(&mut homes, slot).map(|()| {
                homes.insert(
                    slot.to_owned(),
                    PinnedHome::Live {
                        home: codex_home,
                        pid,
                        start_identity: record.start_identity.clone(),
                    },
                );
            })
        };
        if let Err(error) = pinned {
            launched.kill_process_group();
            let mut child = launched.child;
            let _ = child.wait().await;
            return Err(error);
        }
        let mut child = launched.child;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let ready = match serde_json::to_vec(&record) {
            Ok(bytes) => match write_durably(&dirs.meta, HOST_FILE, &bytes) {
                Ok(()) => self.await_ready(&dirs, &record).await,
                Err(error) => Err(error),
            },
            Err(error) => Err(PoolError::Launch(format!("codex: host record: {error}"))),
        };
        match ready {
            Ok(conn) => Ok(StartedHost {
                handle: CodexHost {
                    dirs,
                    conn,
                    contained: record.contained,
                    worktree: record.worktree,
                },
                control_channel_uri: uri,
            }),
            Err(error) => match self.stop_proven(&record).await {
                Ok(()) => {
                    self.unpin(slot, Some(pid));
                    Err(error)
                }
                Err(stop) => {
                    tracing::warn!(%stop, %error, "a codex app-server that never became ready may still run; keeping its pin");
                    Err(stop)
                }
            },
        }
    }

    /// SIGTERMs the identity-verified host; `NotRunning` only once its exit is proven, else what the signal did.
    async fn signal_and_prove(&self, record: &HostRecord) -> Result<TerminateOutcome, PoolError> {
        let signalled = self.signal(record)?;
        if signalled == TerminateOutcome::NotRunning {
            return Ok(signalled);
        }
        let proof = HostProof {
            host: self.host.clone(),
            pid: record.pid,
            start_identity: record.start_identity.clone(),
            grace: self.config.exit_grace,
        };
        Ok(match proof.exited().await {
            true => TerminateOutcome::NotRunning,
            false => signalled,
        })
    }

    /// Like [`Self::signal_and_prove`], but an exit it cannot prove is an error.
    async fn stop_proven(&self, record: &HostRecord) -> Result<(), PoolError> {
        match self.signal_and_prove(record).await? {
            TerminateOutcome::NotRunning => Ok(()),
            _ => Err(PoolError::Unverified(format!(
                "codex: app-server pid {} did not exit after SIGTERM",
                record.pid
            ))),
        }
    }
}

impl HostLauncher for CodexLauncher {
    type Handle = CodexHost;

    /// `slot` is [`host_slot`]: the host is started for the one agent `prepare` recorded under it.
    fn start<'a>(
        &'a self,
        slot: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<CodexHost>, PoolError>> {
        Box::pin(async move {
            transport::supported()?;
            let started = self.start_host(slot, instance_id).await;
            if started.is_err() {
                self.unpin(slot, None);
            }
            started
        })
    }

    fn connect<'a>(&'a self, uri: &'a str) -> Io<'a, Result<CodexHost, PoolError>> {
        Box::pin(async move {
            transport::supported()?;
            let dirs = self.locate(uri)?;
            let record = self.verify_reattach_dir(&dirs, None)?;
            let conn = Conn::open(
                &dirs.address.socket,
                self.config.request_timeout,
                self.config.ingress(),
            )
            .await
            .map_err(|error| PoolError::Launch(format!("codex: {error}")))?;
            Ok(CodexHost {
                dirs,
                conn,
                contained: record.contained,
                worktree: record.worktree,
            })
        })
    }

    fn is_alive(&self, handle: &CodexHost) -> bool {
        handle.conn.is_open()
    }

    fn stop<'a>(&'a self, handle: &'a CodexHost) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.conn.close("codex host stopped");
            let record = Self::record_of(&handle.dirs.meta)?;
            self.stop_proven(&record).await?;
            self.retire_pin(&record.slot(), record.pid);
            // The instance dir stays: its records are the durable proof of exit and unbinds.
            if handle.dirs.address.instance_id.is_some()
                && let Err(error) = std::fs::remove_dir_all(handle.dirs.address.socket_dir())
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "codex: could not remove a stopped host's socket dir");
            }
            Ok(())
        })
    }

    fn write_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.write_record(&BindingRecord {
                resume_attempt_id: binding.resume_attempt_id.clone(),
                session_gen: binding.session_gen,
                session_bind_token: binding.session_bind_token.clone(),
                control_channel_uri: binding.control_channel_uri.clone(),
                thread_id: None,
                unbound: false,
            })
        })
    }

    /// Only a live binding record is ever held; its thread counts once loaded in the live host, and an unconfirmed one is matched against unconfirmed loaded threads' `threadSource` tags.
    fn lookup<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>> {
        Box::pin(handle.lookup_binding(binding))
    }

    fn stored_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .read_record(session_bind_token)?
                .map(|record| DurableBinding {
                    binding: record.binding(),
                    unbound: record.unbound,
                }))
        })
    }

    fn remove_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let thread_id = handle
                .read_record(&binding.session_bind_token)?
                .and_then(|record| record.thread_id);
            handle.write_record(&BindingRecord {
                resume_attempt_id: binding.resume_attempt_id.clone(),
                session_gen: binding.session_gen,
                session_bind_token: binding.session_bind_token.clone(),
                control_channel_uri: binding.control_channel_uri.clone(),
                thread_id,
                unbound: true,
            })
        })
    }
}

struct Delivered {
    attempt: TurnAttempt,
    accepted: TurnAccepted,
    turn_id: String,
    cancel_requested: bool,
    /// Reported to the observer; an interrupt refused after this is a benign race, not a rejection.
    settled: bool,
}

#[derive(Default)]
struct Book {
    delivered: BTreeMap<String, Delivered>,
    /// `turn/start` was sent but its answer lost; the host may be running these.
    uncertain: BTreeSet<String>,
    closed: Option<String>,
}

/// The part of a session its event pump needs; it holds no host reference, so a dropped adapter frees the host.
struct Core {
    agent_id: String,
    /// The binding's own identity; every usage sample carries it, never the live session's.
    identity: SampleSession,
    model: Mutex<String>,
    /// The thread's cumulative `total.totalTokens` last counted; a snapshot that does not advance it repeats a call already counted.
    counted_total: Mutex<u64>,
    /// What proves the host process gone when the control socket closes.
    host: Option<HostProof>,
    /// Bytes of events for unclaimed turns held back; older ones are dropped past it.
    orphan_bytes_max: usize,
    thread_id: String,
    book: Mutex<Book>,
}

/// One codex thread bound to an akort session, keyed in [`CodexAppServer`] by its `session_bind_token`.
struct Session {
    core: Arc<Core>,
    /// The [`host_slot`] of the agent host this session lives on.
    slot: String,
    binding: SessionBinding,
    instance: Arc<HostInstance<CodexHost>>,
    events: Arc<Inbox>,
    observer: Option<Arc<dyn TurnObserver>>,
    /// Created by this daemon, so it cannot hold a turn this daemon did not deliver.
    fresh: bool,
    /// Serialises `turn/start` per session so a retried intent is never sent twice.
    delivery: tokio::sync::Mutex<()>,
    pump: Mutex<Option<JoinHandle<()>>>,
}

impl Session {
    fn launch(&self) -> SessionLaunch {
        in_process_launch(self.core.thread_id.clone(), &self.binding)
    }
}

pub struct CodexAppServer {
    supervisor: SharedHostSupervisor<CodexLauncher>,
    observer: Option<Arc<dyn TurnObserver>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    steer_since: Option<Version>,
}

impl CodexAppServer {
    pub fn new(host: Arc<dyn ProcessHost>, config: CodexConfig) -> Self {
        let steer_since = config.steer_since;
        Self {
            supervisor: SharedHostSupervisor::new(CodexLauncher::new(config, host)),
            observer: None,
            sessions: Mutex::new(BTreeMap::new()),
            steer_since,
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.observer.as_ref()
    }

    fn session(&self, launch: &SessionLaunch) -> Result<Arc<Session>, PoolError> {
        self.sessions
            .lock()
            .get(&launch.session_bind_token)
            .filter(|session| session.core.thread_id == launch.external_session_id)
            .cloned()
            .ok_or_else(|| {
                PoolError::Launch(format!(
                    "codex: no live session for {}",
                    launch.external_session_id
                ))
            })
    }

    /// How the host behind `launch` was started, if this adapter holds its session.
    pub fn containment_mode(&self, launch: &SessionLaunch) -> Option<ContainmentMode> {
        self.session(launch)
            .ok()
            .map(|session| match session.instance.handle.contained {
                true => ContainmentMode::Contained,
                false => ContainmentMode::UncontainedOverride,
            })
    }

    /// The agent's current host, which must be the one `binding` was prepared on.
    async fn bound_host(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Result<Arc<HostInstance<CodexHost>>, PoolError> {
        let slot = host_slot(&key.account_key, &key.agent_id);
        self.supervisor.reserve_binding(&slot, binding).await?;
        let instance = self.supervisor.ensure(&slot).await?;
        if binding.control_channel_uri.as_deref() != Some(&instance.control_channel_uri) {
            return Err(PoolError::BindingMismatch(
                "codex host was replaced after prepare".into(),
            ));
        }
        Ok(instance)
    }

    /// Creates or loads a thread under `binding`; `resume` names the thread to load.
    async fn open(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
        resume: Option<&str>,
    ) -> Result<SessionLaunch, PoolError> {
        transport::supported()?;
        let launcher = self.supervisor.launcher();
        launcher.resolve_and_verify_account_home(
            &key.account_key,
            &host_slot(&key.account_key, &key.agent_id),
            Some(&spec.env),
            None,
        )?;
        let mcp_config = launcher.thread_mcp_config(key, spec)?;
        let instance = self.bound_host(key, binding).await?;
        instance.handle.check_cwd(&spec.cwd)?;
        let mut params = json!({ "cwd": spec.cwd, "approvalPolicy": "never" });
        if let Some(model) = &spec.model {
            params["model"] = json!(model);
        }
        params["config"] = thread_config(mcp_config, spec.role());
        if instance.handle.contained {
            params["sandbox"] = json!("danger-full-access");
        }
        let method = match resume {
            Some(thread_id) => {
                params["threadId"] = json!(thread_id);
                params["excludeTurns"] = json!(true);
                "thread/resume"
            }
            None => {
                params["threadSource"] = json!(bind_tag(&binding.session_bind_token));
                params["ephemeral"] = json!(false);
                "thread/start"
            }
        };
        let opened = match instance.handle.conn.request(method, params).await {
            Ok(opened) => opened,
            // An error can follow thread creation, so the binding stays held for reattach to judge.
            Err(error) => return Err(error.into_pool(method)),
        };
        let thread_id = str_at(&opened, "/thread/id")
            .filter(|id| resume.is_none_or(|wanted| wanted == *id))
            .ok_or_else(|| {
                PoolError::BindingMismatch(format!("codex {method} returned another thread"))
            })?
            .to_owned();
        match instance.handle.read_record(&binding.session_bind_token) {
            Ok(Some(mut record)) => {
                record.thread_id = Some(thread_id.clone());
                if let Err(error) = instance.handle.write_record(&record) {
                    tracing::warn!(%error, "codex binding left unconfirmed; reattach falls back to its tag");
                }
            }
            Ok(None) => {
                return Err(PoolError::BindingMismatch(
                    "codex binding record vanished during the session RPC".into(),
                ));
            }
            Err(error) => tracing::warn!(%error, "codex binding record unreadable"),
        }
        let counted = self.counted_before(key, &thread_id).await;
        let session = self.attach(key, binding, instance, thread_id, resume.is_none(), counted)?;
        if let Some(model) = str_at(&opened, "/model") {
            *session.core.model.lock() = model.to_owned();
        }
        Ok(session.launch())
    }

    /// The thread total already counted: the committed watermark, or a live session's own count when its settle has not committed yet.
    async fn counted_before(&self, key: &SessionKey, thread_id: &str) -> u64 {
        let committed = match &self.observer {
            Some(observer) => observer.thread_watermark(&key.account_key, thread_id).await,
            None => 0,
        };
        let live = self
            .sessions
            .lock()
            .values()
            .filter(|session| session.core.thread_id == thread_id)
            .map(|session| *session.core.counted_total.lock())
            .max()
            .unwrap_or(0);
        committed.max(live)
    }

    fn attach(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        instance: Arc<HostInstance<CodexHost>>,
        thread_id: String,
        fresh: bool,
        counted: u64,
    ) -> Result<Arc<Session>, PoolError> {
        let events = Inbox::new(instance.handle.conn.space.clone());
        if !instance.handle.conn.route(&thread_id, events.clone()) {
            return Err(PoolError::Launch("codex host connection closed".into()));
        }
        let launcher = self.supervisor.launcher();
        let host = CodexLauncher::record_of(&instance.handle.dirs.meta)
            .ok()
            .map(|record| HostProof {
                host: launcher.host.clone(),
                pid: record.pid,
                start_identity: record.start_identity,
                grace: launcher.config.exit_grace,
            });
        let core = Arc::new(Core {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(binding.session_gen),
            model: Mutex::new(String::new()),
            counted_total: Mutex::new(counted),
            host,
            orphan_bytes_max: launcher.config.ingress().spill,
            thread_id,
            book: Mutex::new(Book::default()),
        });
        let pump = tokio::spawn(pump(core.clone(), events.clone(), self.observer.clone()));
        let session = Arc::new(Session {
            core,
            slot: host_slot(&key.account_key, &key.agent_id),
            binding: binding.clone(),
            instance,
            events,
            observer: self.observer.clone(),
            fresh,
            delivery: tokio::sync::Mutex::new(()),
            pump: Mutex::new(Some(pump)),
        });
        let replaced = self
            .sessions
            .lock()
            .insert(binding.session_bind_token.clone(), session.clone());
        if let Some(pump) = replaced.and_then(|replaced| replaced.pump.lock().take()) {
            pump.abort();
        }
        Ok(session)
    }

    /// Stops routing a session's events and settles whatever it still had in flight.
    fn detach(&self, session: &Session, reason: &str) {
        let conn = &session.instance.handle.conn;
        if conn.unroute(&session.core.thread_id).is_some() {
            session.events.control(Inbound::Closed {
                reason: reason.to_owned(),
                remote: false,
            });
        }
    }

    /// `None` when the host at `dirs` verifies for `key`; else `Absent` once `binding` is provably gone there, `Mismatch` otherwise.
    fn unverified(
        &self,
        dirs: &HostDirs,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Option<ReattachRefused> {
        let launcher = self.supervisor.launcher();
        launcher
            .verify_reattach_dir(dirs, Some(key))
            .err()
            .map(
                |_| match launcher.legacy_binding_gone(&dirs.meta, &key.account_key, binding) {
                    true => ReattachRefused::Absent,
                    false => ReattachRefused::Mismatch,
                },
            )
    }

    /// Owner-authorized retirement of a host that fails reattach verification (e.g. a pre-upgrade record without
    /// `CODEX_HOME`): `NotRunning` once its recorded process is proven exited, so a held session's reattach reads `Absent`.
    pub async fn retire_unverified_host(&self, uri: &str) -> Result<TerminateOutcome, PoolError> {
        let launcher = self.supervisor.launcher();
        let dirs = launcher.locate(uri)?;
        let record = CodexLauncher::record_of(&dirs.meta)?;
        match launcher.verify_reattach_dir(&dirs, None) {
            Err(PoolError::LaunchRefused(_)) => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(PoolError::LaunchRefused(
                    "codex: host verifies; retire its sessions instead".into(),
                ));
            }
        }
        let outcome = if launcher.host_exited(&record) {
            TerminateOutcome::NotRunning
        } else {
            launcher.signal_and_prove(&record).await?
        };
        if outcome == TerminateOutcome::NotRunning {
            launcher.unpin(&record.slot(), Some(record.pid));
        }
        Ok(outcome)
    }

    async fn reattach_live(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Result<Reattached, ReattachRefused> {
        let existing = self
            .sessions
            .lock()
            .get(&binding.session_bind_token)
            .cloned();
        if let Some(session) = existing {
            if session.binding != *binding {
                return Err(ReattachRefused::Mismatch);
            }
            if let Some(refused) = self.unverified(&session.instance.handle.dirs, key, binding) {
                self.sessions.lock().remove(&binding.session_bind_token);
                return Err(refused);
            }
            if session.instance.handle.conn.is_open() {
                return Ok(Reattached {
                    launch: session.launch(),
                    session_gen: binding.session_gen,
                });
            }
            self.sessions.lock().remove(&binding.session_bind_token);
        }
        if let Some(uri) = binding.control_channel_uri.as_deref() {
            let launcher = self.supervisor.launcher();
            let Ok(dirs) = launcher.locate(uri) else {
                return Err(ReattachRefused::Mismatch);
            };
            if let Some(refused) = self.unverified(&dirs, key, binding) {
                return Err(refused);
            }
        }
        let target = self
            .supervisor
            .reattach(&host_slot(&key.account_key, &key.agent_id), binding)
            .await?;
        let conn = target.instance.handle.conn.clone();
        let counted = self.counted_before(key, &target.external_session_id).await;
        let session = self
            .attach(
                key,
                binding,
                target.instance,
                target.external_session_id.clone(),
                false,
                counted,
            )
            .map_err(|_| ReattachRefused::Mismatch)?;
        // A new connection only sees a loaded thread's events once it resumes (subscribes to) it.
        let mut subscribe = json!({ "threadId": target.external_session_id, "excludeTurns": true });
        if session.instance.handle.contained {
            subscribe["sandbox"] = json!("danger-full-access");
        }
        let subscribed = conn
            .request("thread/resume", subscribe)
            .await
            .ok()
            .filter(|resumed| {
                str_at(resumed, "/thread/id") == Some(target.external_session_id.as_str())
            });
        let Some(subscribed) = subscribed else {
            self.sessions.lock().remove(&binding.session_bind_token);
            self.detach(&session, "codex reattach could not subscribe");
            return Err(ReattachRefused::Mismatch);
        };
        if let Some(model) = str_at(&subscribed, "/model") {
            model.clone_into(&mut session.core.model.lock());
        }
        Ok(Reattached {
            launch: session.launch(),
            session_gen: binding.session_gen,
        })
    }
}

impl Observed for CodexAppServer {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        CodexAppServer::with_observer(self, observer)
    }
}

/// The provider path an account without its own route endpoint is probed on.
pub const CODEX_API_BASE: &str = "https://api.openai.com";

fn thread_config(mcp_config: Option<Value>, role: Option<CanonicalRole>) -> Value {
    let mut config = match mcp_config {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    for feature in codex_disabled_features(role) {
        config.insert(feature.into(), json!(false));
    }
    Value::Object(config)
}

impl RuntimeAdapter for CodexAppServer {
    fn adapter_key(&self) -> &'static str {
        "codex"
    }

    fn probe<'a>(
        &'a self,
        target: &'a crate::harness::pool::ProbeTarget,
    ) -> Io<'a, crate::harness::pool::ProbeOutcome> {
        Box::pin(crate::harness::outage::probe_fixed_base(
            target,
            CODEX_API_BASE,
        ))
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::Multiplexed
    }

    /// Ensures the agent's contained, reconnectable host; its URI is persisted before any session RPC.
    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            transport::supported()?;
            let slot = host_slot(&key.account_key, &key.agent_id);
            let launcher = self.supervisor.launcher();
            launcher.resolve_and_verify_account_home(
                &key.account_key,
                &slot,
                Some(&spec.env),
                None,
            )?;
            let context = launcher.host_context(key, spec)?;
            launcher.contexts.lock().insert(slot.clone(), context);
            let instance = self.supervisor.ensure(&slot).await?;
            instance.handle.check_cwd(&spec.cwd)?;
            Ok(Prepared {
                control_channel_uri: Some(instance.control_channel_uri.clone()),
            })
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(self.open(key, spec, binding, None))
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(self.open(key, spec, binding, Some(external_session_id)))
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(self.reattach_live(key, binding))
    }

    /// Unbinds the session only; the agent's host keeps serving its other sessions.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let owned = self.sessions.lock().remove(&launch.session_bind_token);
            let Some(session) = owned else {
                // Detached teardown masks connect errors as unproven, so a host without the transport says so first.
                transport::supported()?;
                let launcher = self.supervisor.launcher();
                if let Some(uri) = launch.control_channel_uri.as_deref()
                    && let Ok(dirs) = launcher.locate(uri)
                    && matches!(
                        launcher.verify_reattach_dir(&dirs, None),
                        Err(PoolError::LaunchRefused(_))
                    )
                {
                    return launcher
                        .retire_detached_unverified_binding(
                            uri,
                            &launch.session_bind_token,
                            &launch.external_session_id,
                        )
                        .await;
                }
                return terminate_detached(&self.supervisor, launch, "codex").await;
            };
            self.detach(&session, "codex session terminated");
            let pump = session.pump.lock().take();
            if let Some(pump) = pump {
                let _ = pump.await;
            }
            let conn = &session.instance.handle.conn;
            let unsubscribe = json!({ "threadId": session.core.thread_id });
            if let Err(error) = conn.request("thread/unsubscribe", unsubscribe).await {
                tracing::debug!(?error, "codex thread/unsubscribe failed");
            }
            match self
                .supervisor
                .unbind(&session.slot, &session.binding, &session.core.thread_id)
                .await?
            {
                true => Ok(TerminateOutcome::NotRunning),
                false => Err(PoolError::BindingMismatch(format!(
                    "codex: no host proof that binding {} is gone",
                    session.binding.session_bind_token
                ))),
            }
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let turn = turn.clone();
            // Detached so a dropped caller cannot leave a sent but unrecorded turn.
            tokio::spawn(deliver(session, turn))
                .await
                .map_err(|error| PoolError::Launch(format!("codex: delivery task: {error}")))?
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            let Ok(session) = self.session(launch) else {
                return TurnReconcile::Unknown(format!(
                    "codex session {} is not live in this daemon",
                    launch.external_session_id
                ));
            };
            let _delivery = session.delivery.lock().await;
            let book = session.core.book.lock();
            if let Some(delivered) = book.delivered.get(intent_key) {
                return TurnReconcile::Accepted(delivered.accepted.clone());
            }
            if book.uncertain.contains(intent_key) {
                return TurnReconcile::Unknown("codex turn/start answer was lost".into());
            }
            match session.fresh {
                true => TurnReconcile::NotExecuted,
                false => TurnReconcile::Unknown(
                    "codex session was resumed or reattached; earlier deliveries are not visible"
                        .into(),
                ),
            }
        })
    }

    /// Sends `turn/interrupt` for the attempt's codex turn; it settles `Cancelled` when codex reports it interrupted.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let turn_id = {
                let _delivery = session.delivery.lock().await;
                let mut book = session.core.book.lock();
                match book.delivered.get_mut(&attempt.intent_key) {
                    Some(delivered) if delivered.attempt == *attempt => {
                        delivered.cancel_requested = true;
                        delivered.turn_id.clone()
                    }
                    _ => return Ok(()),
                }
            };
            let interrupt = json!({ "threadId": session.core.thread_id, "turnId": turn_id });
            let refused = session
                .instance
                .handle
                .conn
                .request("turn/interrupt", interrupt)
                .await
                .err();
            match refused {
                None => Ok(()),
                Some(RpcError::Rejected(..)) if settled(&session.core, &attempt.intent_key) => {
                    Ok(())
                }
                Some(error) => Err(error.into_pool("turn/interrupt")),
            }
        })
    }

    /// Injects `text` into the attempt's running codex turn with `turn/steer`, on a host at or above the pinned version.
    fn steer_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let conn = &session.instance.handle.conn;
            if !matches!((self.steer_since, conn.version()), (Some(pin), Some(host)) if host >= pin)
            {
                return Err(PoolError::Unsupported("steer_turn"));
            }
            let turn_id = {
                let _delivery = session.delivery.lock().await;
                let book = session.core.book.lock();
                match book.delivered.get(&attempt.intent_key) {
                    Some(delivered) if delivered.attempt == *attempt && !delivered.settled => {
                        delivered.turn_id.clone()
                    }
                    _ => {
                        return Err(PoolError::TurnRejected(
                            "codex: the attempt is not a running turn".into(),
                        ));
                    }
                }
            };
            let steer = json!({
                "threadId": session.core.thread_id,
                "expectedTurnId": turn_id,
                "input": [{ "type": "text", "text": text }],
            });
            let answered = conn
                .request("turn/steer", steer)
                .await
                .map_err(|error| error.into_pool("turn/steer"))?;
            match str_at(&answered, "/turnId") == Some(turn_id.as_str()) {
                true => Ok(()),
                false => Err(PoolError::Launch(
                    "codex: turn/steer answered for another turn".into(),
                )),
            }
        })
    }

    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move {
            let session = self.session(launch).ok()?;
            let book = session.core.book.lock();
            book.delivered
                .get(&attempt.intent_key)
                .filter(|delivered| delivered.attempt == *attempt)
                .map(|delivered| delivered.turn_id.clone())
        })
    }

    /// Adopts the persisted `provider_turn_id` into a reattached session: a turn still running settles through the pump, one that already ended is reported now.
    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let Some(turn_id) = provider_turn_id else {
                return Err(PoolError::Unsupported(
                    "resume_tracking without a provider turn id",
                ));
            };
            let _delivery = session.delivery.lock().await;
            if let Some(delivered) = session.core.book.lock().delivered.get(&attempt.intent_key) {
                return match delivered.attempt == *attempt && delivered.turn_id == turn_id {
                    true => Ok(()),
                    false => Err(PoolError::BindingMismatch(format!(
                        "codex: {} already tracks another turn",
                        attempt.intent_key
                    ))),
                };
            }
            let conn = &session.instance.handle.conn;
            let turn = find_turn(conn, &session.core.thread_id, turn_id)
                .await
                .map_err(|error| error.into_pool("thread/turns/list"))?
                .ok_or_else(|| {
                    PoolError::Launch(format!("codex: the thread has no turn {turn_id}"))
                })?;
            let Some(status) = turn_status(&turn) else {
                return Err(PoolError::Launch(format!(
                    "codex: turn {turn_id} has no known status"
                )));
            };
            let ended = status != TurnStatus::InProgress;
            {
                let mut book = session.core.book.lock();
                if let Some(reason) = &book.closed {
                    return Err(PoolError::Launch(format!(
                        "codex: session closed: {reason}"
                    )));
                }
                book.delivered.insert(
                    attempt.intent_key.clone(),
                    Delivered {
                        attempt: attempt.clone(),
                        accepted: TurnAccepted {
                            runtime_ack_id: ack_id(&session.core.thread_id, turn_id),
                        },
                        turn_id: turn_id.to_owned(),
                        cancel_requested: false,
                        settled: ended,
                    },
                );
                if !ended
                    && !session
                        .events
                        .control(Inbound::Claim(turn_id.to_owned(), attempt.clone()))
                {
                    book.delivered.remove(&attempt.intent_key);
                    return Err(PoolError::Launch("codex session closed".into()));
                }
            }
            if let Some(outcome) = turn_outcome(&turn, false)
                && let Some(observer) = &session.observer
            {
                let agent_id = &session.core.agent_id;
                if let Some(signal) = turn_signal(&turn) {
                    observer.on_provider_error(agent_id, attempt, signal).await;
                }
                observer.on_turn_settled(agent_id, attempt, outcome).await;
            }
            Ok(())
        })
    }

    /// Interrupts `provider_turn_id` only after the thread proves it is running; an unproven turn is never reported as cancelled.
    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let Ok(session) = self.session(launch) else {
                return CancelOutcome::Unknown;
            };
            {
                let _delivery = session.delivery.lock().await;
                let mut book = session.core.book.lock();
                if let Some(delivered) = book.delivered.get_mut(&attempt.intent_key) {
                    if delivered.attempt != *attempt || delivered.turn_id != provider_turn_id {
                        return CancelOutcome::Unknown;
                    }
                    if delivered.settled {
                        return CancelOutcome::AlreadyTerminal;
                    }
                    delivered.cancel_requested = true;
                }
            }
            let conn = &session.instance.handle.conn;
            let thread_id = &session.core.thread_id;
            let running = |turn: Result<Option<Value>, RpcError>| match turn {
                Ok(Some(turn)) => turn_status(&turn).map(|status| status == TurnStatus::InProgress),
                _ => None,
            };
            match running(find_turn(conn, thread_id, provider_turn_id).await) {
                Some(true) => {}
                Some(false) => return CancelOutcome::AlreadyTerminal,
                None => return CancelOutcome::Unknown,
            }
            let interrupt = json!({ "threadId": thread_id, "turnId": provider_turn_id });
            match conn.request("turn/interrupt", interrupt).await {
                Ok(_) => CancelOutcome::Cancelled,
                Err(_) => match running(find_turn(conn, thread_id, provider_turn_id).await) {
                    Some(false) => CancelOutcome::AlreadyTerminal,
                    _ => CancelOutcome::Unknown,
                },
            }
        })
    }
}

const TURN_LIST_PAGE: u32 = 25;
const TURN_LIST_PAGES: usize = 8;

fn ack_id(thread_id: &str, turn_id: &str) -> String {
    format!("codex:{thread_id}:{turn_id}")
}

/// `turn_id` as the thread lists it, newest first, within the bounded recent history.
async fn find_turn(conn: &Conn, thread_id: &str, turn_id: &str) -> Result<Option<Value>, RpcError> {
    let mut cursor = Value::Null;
    for _ in 0..TURN_LIST_PAGES {
        let page = conn
            .request(
                "thread/turns/list",
                json!({
                    "threadId": thread_id,
                    "itemsView": "notLoaded",
                    "limit": TURN_LIST_PAGE,
                    "cursor": cursor,
                }),
            )
            .await?;
        let found = page
            .get("data")
            .and_then(Value::as_array)
            .and_then(|turns| {
                turns
                    .iter()
                    .find(|turn| str_at(turn, "/id") == Some(turn_id))
            });
        if let Some(turn) = found {
            return Ok(Some(turn.clone()));
        }
        match str_at(&page, "/nextCursor") {
            Some(next) => cursor = json!(next),
            None => return Ok(None),
        }
    }
    Ok(None)
}

fn turn_input(turn: &TurnRequest) -> Value {
    let mut input = Vec::new();
    if let Some(replay) = &turn.replay {
        input.push(json!({ "type": "text", "text": render_replay(replay) }));
    }
    input.push(json!({ "type": "text", "text": turn.text }));
    Value::Array(input)
}

async fn deliver(session: Arc<Session>, turn: TurnRequest) -> Result<TurnAccepted, PoolError> {
    let _delivery = session.delivery.lock().await;
    let intent_key = &turn.attempt.intent_key;
    {
        let book = session.core.book.lock();
        if let Some(delivered) = book.delivered.get(intent_key) {
            return Ok(delivered.accepted.clone());
        }
        if book.uncertain.contains(intent_key) {
            return Err(PoolError::Launch(format!(
                "codex: delivery of {intent_key} has an unknown outcome; reconcile it"
            )));
        }
        if let Some(reason) = &book.closed {
            return Err(PoolError::Launch(format!(
                "codex: session closed: {reason}"
            )));
        }
    }
    let params = json!({
        "threadId": session.core.thread_id,
        "input": turn_input(&turn),
        "clientUserMessageId": intent_key,
    });
    let started = session
        .instance
        .handle
        .conn
        .request("turn/start", params)
        .await;
    let turn_id = match started {
        Ok(started) => str_at(&started, "/turn/id").map(str::to_owned),
        Err(RpcError::Lost(detail)) => {
            session
                .core
                .book
                .lock()
                .uncertain
                .insert(intent_key.clone());
            return Err(RpcError::Lost(detail).into_pool("turn/start"));
        }
        Err(error) => {
            let signal = match &error {
                RpcError::Rejected(_, message, data) => rejection_signal(message, data.as_ref()),
                _ => None,
            };
            if let (Some(signal), Some(observer)) = (&signal, &session.observer) {
                observer
                    .on_provider_error(&session.core.agent_id, &turn.attempt, signal.clone())
                    .await;
            }
            // An error response to turn/start is the host refusing it: the turn never started.
            let error = error.into_pool("turn/start");
            return Err(match signal {
                Some(signal) => PoolError::Refused {
                    error: Box::new(error),
                    signal: Box::new(signal),
                },
                None => error,
            });
        }
    };
    let Some(turn_id) = turn_id else {
        session
            .core
            .book
            .lock()
            .uncertain
            .insert(intent_key.clone());
        return Err(PoolError::Launch(
            "codex: turn/start answered without a turn id".into(),
        ));
    };
    let accepted = TurnAccepted {
        runtime_ack_id: ack_id(&session.core.thread_id, &turn_id),
    };
    {
        let mut book = session.core.book.lock();
        book.delivered.insert(
            intent_key.clone(),
            Delivered {
                attempt: turn.attempt.clone(),
                accepted: accepted.clone(),
                turn_id: turn_id.clone(),
                cancel_requested: false,
                settled: false,
            },
        );
        // A session that closed meanwhile cannot claim the turn; it stays open until its outcome is proven.
        session
            .events
            .control(Inbound::Claim(turn_id, turn.attempt.clone()));
    }
    Ok(accepted)
}

struct LiveTurn {
    attempt: TurnAttempt,
    usage: Option<Value>,
    /// Sum of every model call's `last` breakdown this turn.
    calls: CallUsage,
}

impl LiveTurn {
    fn new(attempt: TurnAttempt) -> Self {
        Self {
            attempt,
            usage: None,
            calls: CallUsage::default(),
        }
    }

    /// Adds `last` only when the thread's cumulative total advanced past what was already counted.
    fn add_call(&mut self, core: &Core, usage: &Value) {
        let total = u64_at(usage, "/total/totalTokens");
        {
            let mut counted = core.counted_total.lock();
            if total <= *counted {
                return;
            }
            *counted = total;
        }
        let input = u64_at(usage, "/last/inputTokens");
        let cached = u64_at(usage, "/last/cachedInputTokens");
        let calls = &mut self.calls;
        calls.uncached_input_tokens += input.saturating_sub(cached);
        calls.cached_read_tokens += cached;
        calls.output_tokens += u64_at(usage, "/last/outputTokens");
        calls.reasoning_tokens += u64_at(usage, "/last/reasoningOutputTokens");
        calls.context_window_tokens = u64_at(usage, "/modelContextWindow");
    }
}

/// Applies a session's inbound events in order, reporting each to the observer under its claimed attempt.
async fn pump(core: Arc<Core>, inbound: Arc<Inbox>, observer: Option<Arc<dyn TurnObserver>>) {
    let observer = observer.as_deref();
    let mut turns: HashMap<String, LiveTurn> = HashMap::new();
    let mut orphans: VecDeque<(String, Value, usize)> = VecDeque::new();
    let mut orphan_bytes = 0usize;
    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::Claim(turn_id, attempt) => {
                turns.insert(turn_id.clone(), LiveTurn::new(attempt));
                let (held, kept): (VecDeque<_>, VecDeque<_>) =
                    orphans.drain(..).partition(|(id, ..)| *id == turn_id);
                orphans = kept;
                orphan_bytes = orphans.iter().map(|(.., size)| size).sum();
                for (_, event, _) in held {
                    apply(&core, &mut turns, &turn_id, &event, observer).await;
                }
            }
            Inbound::Event(event, size) => {
                let Some(turn_id) = str_at(&event, "/params/turnId")
                    .or_else(|| str_at(&event, "/params/turn/id"))
                    .map(str::to_owned)
                else {
                    continue;
                };
                if turns.contains_key(&turn_id) {
                    apply(&core, &mut turns, &turn_id, &event, observer).await;
                } else {
                    orphan_bytes += size;
                    orphans.push_back((turn_id, event, size));
                    while orphans.len() > ORPHAN_EVENTS_KEPT || orphan_bytes > core.orphan_bytes_max
                    {
                        let Some((.., dropped)) = orphans.pop_front() else {
                            break;
                        };
                        orphan_bytes -= dropped;
                    }
                }
            }
            Inbound::Closed { reason, remote } => {
                core.book.lock().closed = Some(reason.clone());
                inbound.close();
                while let Some(late) = inbound.try_recv() {
                    if let Inbound::Claim(turn_id, attempt) = late {
                        turns.insert(turn_id, LiveTurn::new(attempt));
                    }
                }
                // A closed stream says nothing about the turn: only a host seen exiting ends it.
                let host_gone = match (&core.host, remote && !turns.is_empty()) {
                    (Some(proof), true) => proof.exited().await,
                    _ => false,
                };
                if !host_gone {
                    if !turns.is_empty() {
                        tracing::warn!(%reason, open = turns.len(), "codex stream closed with the host still running; turns stay open for reattach");
                    }
                    return;
                }
                for (turn_id, live) in turns.drain() {
                    let outcome = match settle(&core, &turn_id) {
                        true => TurnOutcome::Cancelled,
                        false => TurnOutcome::Failed(reason.clone()),
                    };
                    if let Some(observer) = observer {
                        observer
                            .on_turn_settled(&core.agent_id, &live.attempt, outcome)
                            .await;
                    }
                }
                return;
            }
        }
    }
}

fn cancel_requested(core: &Core, turn_id: &str) -> bool {
    core.book
        .lock()
        .delivered
        .values()
        .any(|delivered| delivered.turn_id == turn_id && delivered.cancel_requested)
}

/// Marks `turn_id` settled before it is reported; returns whether a cancel was requested for it.
fn settle(core: &Core, turn_id: &str) -> bool {
    let mut book = core.book.lock();
    let delivered = book
        .delivered
        .values_mut()
        .find(|delivered| delivered.turn_id == turn_id);
    delivered.is_some_and(|delivered| {
        delivered.settled = true;
        delivered.cancel_requested
    })
}

fn settled(core: &Core, intent_key: &str) -> bool {
    core.book
        .lock()
        .delivered
        .get(intent_key)
        .is_some_and(|delivered| delivered.settled)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnStatus {
    InProgress,
    Completed,
    Interrupted,
    Failed,
}

/// The turn's status when codex named one this adapter knows; anything else proves nothing.
fn turn_status(turn: &Value) -> Option<TurnStatus> {
    match str_at(turn, "/status")? {
        "inProgress" => Some(TurnStatus::InProgress),
        "completed" => Some(TurnStatus::Completed),
        "interrupted" => Some(TurnStatus::Interrupted),
        "failed" => Some(TurnStatus::Failed),
        _ => None,
    }
}

/// The terminal outcome the turn proves, or `None` while it runs or its status is unknown.
fn turn_outcome(turn: &Value, cancelled: bool) -> Option<TurnOutcome> {
    match turn_status(turn)? {
        TurnStatus::InProgress => None,
        TurnStatus::Interrupted => Some(TurnOutcome::Cancelled),
        TurnStatus::Failed => Some(TurnOutcome::Failed(
            str_at(turn, "/error/message")
                .unwrap_or("codex turn failed")
                .to_owned(),
        )),
        TurnStatus::Completed if cancelled => Some(TurnOutcome::Cancelled),
        TurnStatus::Completed => Some(TurnOutcome::Completed),
    }
}

/// The classified provider evidence of a failed turn, if codex attributed the failure to the provider.
fn turn_signal(turn: &Value) -> Option<ProviderSignal> {
    match turn_status(turn) {
        Some(TurnStatus::Failed) => provider_signal(turn.get("error")?, chrono::Utc::now()),
        _ => None,
    }
}

/// The provider evidence in a JSON-RPC error's structured `data`, if the host attached any.
fn rejection_signal(message: &str, data: Option<&Value>) -> Option<ProviderSignal> {
    let info = data?
        .get("codexErrorInfo")
        .or_else(|| data?.get("codex_error_info"))?;
    provider_signal(
        &json!({ "message": message, "codexErrorInfo": info }),
        chrono::Utc::now(),
    )
}

fn provider_signal(error: &Value, now: chrono::DateTime<chrono::Utc>) -> Option<ProviderSignal> {
    let (kind, status) = match error.get("codexErrorInfo")? {
        Value::String(kind) => (kind.as_str(), None),
        Value::Object(info) => {
            let (kind, detail) = info.iter().next()?;
            let status = detail
                .get("httpStatusCode")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok());
            (kind.as_str(), status)
        }
        _ => return None,
    };
    let wait = retry_hint(str_at(error, "/message").unwrap_or_default());
    let mut signal = ProviderSignal {
        reason_code: format!("codex:{kind}"),
        ..ProviderSignal::default()
    };
    match kind {
        "usageLimitExceeded"
        | "sessionBudgetExceeded"
        | "apiKeySpendLimitExceeded"
        | "projectSpendLimitExceeded"
        | "organizationSpendLimitExceeded" => {
            signal.http_status = Some(429);
            signal.retry_after_ms = wait;
            signal.resets_at = wait.and_then(|ms| {
                now.checked_add_signed(chrono::Duration::milliseconds(i64::try_from(ms).ok()?))
            });
            signal.quota_window = Some(match wait {
                Some(ms) if ms <= FIVE_HOURS_MS => QuotaWindowKind::FiveHour,
                _ => QuotaWindowKind::Weekly,
            });
        }
        "rateLimitExceeded" => {
            signal.http_status = Some(429);
            signal.retry_after_ms = wait;
            signal.quota_window = Some(QuotaWindowKind::Burst);
        }
        "serverOverloaded" => signal.http_status = Some(529),
        "internalServerError" => signal.http_status = Some(500),
        "unauthorized" => {
            signal.http_status = Some(401);
            signal.credential_rejected = true;
        }
        "modelNotFound" => signal.unknown_model = true,
        "httpConnectionFailed"
        | "responseStreamConnectionFailed"
        | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts" => {
            signal.http_status = status;
            signal.network_failure = status.is_none();
        }
        _ => return None,
    }
    Some(signal)
}

const FIVE_HOURS_MS: u64 = 5 * 3_600_000;

/// The wait codex's message names after "in", such as "in 2 days 3 hours 5 minutes" or "in 20s", in milliseconds.
fn retry_hint(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let mut words = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .skip_while(|word| *word != "in")
        .skip(1)
        .peekable();
    let mut total: Option<u64> = None;
    while let Some(word) = words.next() {
        let digits = word
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(word.len());
        if digits == 0 {
            continue;
        }
        // An oversized count saturates, so the wait reads as unusable rather than absent.
        let count = word[..digits]
            .parse::<u64>()
            .unwrap_or(crate::harness::UNUSABLE_RETRY_AFTER_MS);
        let attached = digits < word.len();
        let unit = match attached {
            true => &word[digits..],
            false => words.peek().copied().unwrap_or_default(),
        };
        let unit_ms: u64 = match unit {
            "d" | "day" | "days" => 86_400_000,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000,
            _ => continue,
        };
        if !attached {
            words.next();
        }
        total = Some(
            total
                .unwrap_or(0)
                .saturating_add(count.saturating_mul(unit_ms)),
        );
    }
    total
}

fn changed_lines(diff: &str) -> u64 {
    diff.lines()
        .filter(|line| {
            (line.starts_with('+') && !line.starts_with("+++"))
                || (line.starts_with('-') && !line.starts_with("---"))
        })
        .count() as u64
}

fn tool_call(item: &Value) -> Option<ToolCallEvent> {
    let id = str_at(item, "/id")?.to_owned();
    let (name, arguments) = match str_at(item, "/type")? {
        "commandExecution" => (
            "shell".to_owned(),
            json!({ "command": item.get("command"), "cwd": item.get("cwd") }),
        ),
        "mcpToolCall" => (
            format!(
                "mcp__{}__{}",
                str_at(item, "/server").unwrap_or_default(),
                str_at(item, "/tool").unwrap_or_default()
            ),
            item.get("arguments").cloned().unwrap_or(Value::Null),
        ),
        "dynamicToolCall" => (
            str_at(item, "/tool").unwrap_or_default().to_owned(),
            item.get("arguments").cloned().unwrap_or(Value::Null),
        ),
        "fileChange" => (
            "apply_patch".to_owned(),
            json!({ "changes": item.get("changes") }),
        ),
        _ => return None,
    };
    Some(ToolCallEvent {
        id,
        name,
        arguments_json: arguments.to_string(),
    })
}

async fn apply(
    core: &Core,
    turns: &mut HashMap<String, LiveTurn>,
    turn_id: &str,
    event: &Value,
    observer: Option<&dyn TurnObserver>,
) {
    let Some(live) = turns.get_mut(turn_id) else {
        return;
    };
    let agent_id = core.agent_id.as_str();
    let params = event.get("params").unwrap_or(&Value::Null);
    match str_at(event, "/method").unwrap_or_default() {
        "item/agentMessage/delta" => {
            if let (Some(observer), Some(delta)) = (observer, str_at(params, "/delta")) {
                observer.on_text(agent_id, &live.attempt, delta).await;
            }
        }
        "item/started" => {
            if let (Some(observer), Some(call)) = (observer, params.get("item").and_then(tool_call))
            {
                observer.on_tool_call(agent_id, &live.attempt, call).await;
            }
        }
        "item/completed" => {
            let (Some(observer), Some(item)) = (observer, params.get("item")) else {
                return;
            };
            match str_at(item, "/type") {
                Some("commandExecution") => {
                    let sample = CommandSample {
                        command: str_at(item, "/command").unwrap_or_default().to_owned(),
                        output_bytes: str_at(item, "/aggregatedOutput").map_or(0, |out| out.len())
                            as u64,
                        elapsed: Duration::from_millis(u64_at(item, "/durationMs")),
                    };
                    observer.on_command(agent_id, sample).await;
                }
                Some("fileChange") if str_at(item, "/status") == Some("completed") => {
                    let changes = item.get("changes").and_then(Value::as_array);
                    for change in changes.into_iter().flatten() {
                        if let Some(path) = str_at(change, "/path") {
                            let loc = changed_lines(str_at(change, "/diff").unwrap_or_default());
                            observer.on_file_edit(agent_id, path, loc).await;
                        }
                    }
                }
                _ => {}
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(usage) = params.get("tokenUsage") {
                live.add_call(core, usage);
                live.usage = Some(usage.clone());
            }
        }
        "turn/completed" => {
            let turn = params.get("turn").unwrap_or(&Value::Null);
            let Some(outcome) = turn_outcome(turn, cancel_requested(core, turn_id)) else {
                tracing::warn!(
                    turn_id,
                    "codex ended a turn without a known terminal status; it stays open"
                );
                return;
            };
            let Some(live) = turns.remove(turn_id) else {
                return;
            };
            settle(core, turn_id);
            let Some(observer) = observer else {
                return;
            };
            if let Some(usage) = &live.usage {
                let sample = UsageSample {
                    context_tokens: u64_at(usage, "/last/inputTokens"),
                    cumulative_input_tokens: u64_at(usage, "/total/inputTokens"),
                    elapsed: Duration::from_millis(u64_at(params, "/turn/durationMs")),
                    session: Some(core.identity.clone()),
                    call: Some(CallUsage {
                        call_key: live.attempt.intent_key.clone(),
                        model_key: core.model.lock().clone(),
                        ..live.calls.clone()
                    }),
                };
                let counted = *core.counted_total.lock();
                observer
                    .on_thread_watermark(
                        agent_id,
                        &live.attempt,
                        &core.identity.account_key,
                        &core.thread_id,
                        counted,
                    )
                    .await;
                observer
                    .on_attempt_usage(agent_id, &live.attempt, sample)
                    .await;
            }
            if let Some(signal) = turn_signal(turn) {
                observer
                    .on_provider_error(agent_id, &live.attempt, signal)
                    .await;
            }
            observer
                .on_turn_settled(agent_id, &live.attempt, outcome)
                .await;
        }
        _ => {}
    }
}

pub fn codex_disabled_features(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut features = vec!["features.multi_agent"];
    if role.is_some_and(role_is_read_only) {
        features.push("features.apply_patch_freeform");
    }
    features
}

#[cfg(all(test, not(unix)))]
mod non_unix_tests {
    use super::*;

    #[tokio::test]
    async fn prepare_is_unsupported_without_a_unix_control_socket() {
        let app = CodexAppServer::new(Arc::new(ProcfsHost), CodexConfig::default());
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let prepared = app.prepare(&key, &LaunchSpec::default()).await;
        assert!(
            matches!(prepared, Err(PoolError::Unsupported(_))),
            "{prepared:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

    async fn decode(bytes: Vec<u8>) -> Vec<String> {
        let mut reader = BufReader::new(std::io::Cursor::new(bytes));
        let mut texts = Vec::new();
        while let Ok(message) = ws::read_message(&mut reader, MAX_FRAME_BYTES).await {
            match message {
                ws::Message::Text(text) => texts.push(text),
                ws::Message::Ping(payload) => texts.push(format!("ping:{}", payload.len())),
                ws::Message::Close => texts.push("close".into()),
            }
        }
        texts
    }

    #[tokio::test]
    async fn frames_round_trip_every_length_class_and_fragments() {
        let lengths = [0, 125, 126, 300, 0xFFFF, 70_000];
        let mut stream = Vec::new();
        for len in lengths {
            stream.extend(ws::client_frame(ws::OP_TEXT, "x".repeat(len).as_bytes()));
        }
        stream.extend(ws::client_frame(ws::OP_PING, b"hi"));
        let mut first = ws::client_frame(ws::OP_TEXT, b"frag");
        first[0] &= 0x7F;
        stream.extend(first);
        stream.extend(ws::client_frame(ws::OP_PONG, b""));
        stream.extend(ws::client_frame(ws::OP_CONTINUATION, b"mented"));
        stream.extend(ws::client_frame(ws::OP_CLOSE, b""));
        let mut expected: Vec<String> = lengths.iter().map(|len| "x".repeat(*len)).collect();
        expected.extend(["ping:2".into(), "fragmented".into(), "close".into()]);
        assert_eq!(decode(stream).await, expected);
    }

    struct FixedHost(Liveness);

    impl ProcessHost for FixedHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            self.0
        }
    }

    #[derive(Default)]
    struct Settles(Mutex<Vec<TurnOutcome>>, Mutex<Vec<String>>);

    impl TurnObserver for Settles {
        fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_text<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, delta: &'a str) -> Io<'a, ()> {
            Box::pin(async move { self.1.lock().push(delta.to_owned()) })
        }

        fn on_turn_settled<'a>(
            &'a self,
            _: &'a str,
            _: &'a TurnAttempt,
            outcome: TurnOutcome,
        ) -> Io<'a, ()> {
            Box::pin(async move { self.0.lock().push(outcome) })
        }
    }

    /// Runs a pump over one claimed turn and a closure, returning what it reported.
    async fn settles_after_close(liveness: Liveness, remote: bool) -> Vec<TurnOutcome> {
        let key = SessionKey {
            agent_id: "agent".into(),
            harness_key: "codex".into(),
            provider_key: "openai".into(),
            account_key: "acct".into(),
        };
        let core = Arc::new(Core {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(1),
            model: Mutex::new(String::new()),
            counted_total: Mutex::new(0),
            orphan_bytes_max: 1024,
            host: Some(HostProof {
                host: Arc::new(FixedHost(liveness)),
                pid: std::process::id(),
                start_identity: "test".into(),
                grace: Duration::from_millis(50),
            }),
            thread_id: "thread".into(),
            book: Mutex::new(Book::default()),
        });
        let inbox = Inbox::new(Arc::new(Notify::new()));
        let attempt = TurnAttempt {
            intent_key: "intent".into(),
            turn_id: "turn".into(),
            turn_generation: 1,
        };
        inbox.control(Inbound::Claim("t1".into(), attempt));
        inbox.control(Inbound::Closed {
            reason: "closed".into(),
            remote,
        });
        let settles = Arc::new(Settles::default());
        pump(core, inbox, Some(settles.clone())).await;
        settles.0.lock().clone()
    }

    #[tokio::test]
    async fn a_closed_stream_ends_turns_only_when_the_host_is_seen_gone() {
        assert_eq!(
            settles_after_close(Liveness::Exited, true).await,
            [TurnOutcome::Failed("closed".into())]
        );
        assert_eq!(
            settles_after_close(Liveness::Reused, true).await,
            [TurnOutcome::Failed("closed".into())]
        );
        for liveness in [Liveness::Alive, Liveness::Unknown] {
            assert!(
                settles_after_close(liveness, true).await.is_empty(),
                "{liveness:?}: a live or unproven host may still run the turn"
            );
        }
        assert!(
            settles_after_close(Liveness::Exited, false)
                .await
                .is_empty(),
            "a local unsubscribe never ends a turn"
        );
    }

    fn server_frame(payload: &str) -> Vec<u8> {
        let bytes = payload.as_bytes();
        let mut frame = vec![0x81];
        match bytes.len() {
            len @ 0..=125 => frame.push(len as u8),
            len @ 126..=0xFFFF => {
                frame.push(126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(bytes);
        frame
    }

    /// Accepts one client, upgrades it and answers `initialize`; returns once `initialized` arrived.
    async fn accept_ws(
        listener: &tokio::net::UnixListener,
    ) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
        }
        write
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .await
            .unwrap();
        let ws::Message::Text(init) = ws::read_message(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap()
        else {
            panic!("initialize expected");
        };
        let id = serde_json::from_str::<Value>(&init).unwrap()["id"].clone();
        let answer = json!({ "id": id, "result": { "userAgent": "x/1.0.0" } });
        write
            .write_all(&server_frame(&answer.to_string()))
            .await
            .unwrap();
        ws::read_message(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap();
        (reader, write)
    }

    fn scratch_socket(label: &str) -> PathBuf {
        PathBuf::from(format!(
            "/tmp/akx-{label}-{}.sock",
            &uuid::Uuid::now_v7().simple().to_string()[20..]
        ))
    }

    #[tokio::test]
    async fn a_halt_ends_a_write_blocked_on_a_peer_that_stopped_reading() {
        let path = scratch_socket("halt-write");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (started, started_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let (mut reader, _write) = accept_ws(&listener).await;
            // The first byte of the big frame proves the client's write is under way; then the peer stops reading.
            reader.read_u8().await.unwrap();
            let _ = started.send(());
            let _ = release_rx.await;
            let mut sink = [0u8; 64 * 1024];
            loop {
                match reader.read(&mut sink).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });
        let ingress = Ingress {
            soft: 8 * 1024,
            spill: 32 * 1024,
        };
        let conn = Conn::open(&path, Duration::from_secs(5), ingress)
            .await
            .unwrap();
        conn.send(&json!({ "blob": "x".repeat(16 * 1024 * 1024) }));
        started_rx.await.unwrap();

        conn.close("codex event ingress exceeded its bound");
        let writer = conn.tasks.lock().remove(0);
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the blocked write ended with the connection")
            .unwrap();
        let _ = release.send(());
        tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("the peer saw the connection close")
            .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn fragments_count_against_the_message_bound() {
        let fragments = |total_fin: bool| {
            let mut stream = Vec::new();
            let mut first = ws::client_frame(ws::OP_TEXT, &[b'a'; 10]);
            first[0] &= 0x7F;
            stream.extend(first);
            let mut middle = ws::client_frame(ws::OP_CONTINUATION, &[b'b'; 10]);
            middle[0] &= 0x7F;
            stream.extend(middle);
            let mut last = ws::client_frame(ws::OP_CONTINUATION, &[b'c'; 10]);
            if !total_fin {
                last[0] &= 0x7F;
            }
            stream.extend(last);
            stream
        };
        let read = |limit: u64| async move {
            let mut reader = BufReader::new(std::io::Cursor::new(fragments(true)));
            ws::read_message(&mut reader, limit).await
        };
        assert!(matches!(read(30).await, Ok(ws::Message::Text(text)) if text.len() == 30));
        assert!(
            read(29).await.is_err(),
            "30 reassembled bytes pass a 29 byte bound"
        );
    }

    #[tokio::test]
    async fn a_peer_sees_the_connection_end_once_the_spill_bound_is_passed() {
        let path = scratch_socket("spill");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let peer = tokio::spawn(async move {
            let (mut reader, mut write) = accept_ws(&listener).await;
            let delta = json!({ "method": "item/agentMessage/delta", "params": {
                "threadId": "t", "turnId": "t1", "delta": "x".repeat(4096) } });
            for _ in 0..256 {
                if write
                    .write_all(&server_frame(&delta.to_string()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });
        let ingress = Ingress {
            soft: 8 * 1024,
            spill: 32 * 1024,
        };
        let conn = Conn::open(&path, Duration::from_secs(5), ingress)
            .await
            .unwrap();
        let inbox = Inbox::new(conn.space.clone());
        assert!(conn.route("t", inbox));
        let pending = conn.request("noop", json!({})).await;
        assert!(matches!(pending, Err(RpcError::Lost(_))), "{pending:?}");
        assert!(!conn.is_open());
        tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("the peer saw both socket halves close")
            .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn unclaimed_turn_events_are_held_only_up_to_their_byte_bound() {
        let core = Arc::new(Core {
            agent_id: "agent".into(),
            identity: SessionKey {
                agent_id: "agent".into(),
                harness_key: "codex".into(),
                provider_key: "openai".into(),
                account_key: "acct".into(),
            }
            .sample_session(1),
            model: Mutex::new(String::new()),
            counted_total: Mutex::new(0),
            orphan_bytes_max: 1024,
            host: None,
            thread_id: "thread".into(),
            book: Mutex::new(Book::default()),
        });
        let inbox = Inbox::new(Arc::new(Notify::new()));
        let delta = |text: &str| {
            json!({ "method": "item/agentMessage/delta",
                "params": { "threadId": "t", "turnId": "t1", "delta": text } })
        };
        for index in 0..5 {
            inbox.control(Inbound::Event(delta(&index.to_string()), 500));
        }
        let attempt = TurnAttempt {
            intent_key: "intent".into(),
            turn_id: "turn".into(),
            turn_generation: 1,
        };
        inbox.control(Inbound::Claim("t1".into(), attempt));
        inbox.control(Inbound::Closed {
            reason: "done".into(),
            remote: false,
        });
        let seen = Arc::new(Settles::default());
        pump(core, inbox, Some(seen.clone())).await;
        assert_eq!(
            *seen.1.lock(),
            ["3", "4"],
            "only the newest 1024 bytes were kept"
        );
    }

    #[test]
    fn agent_versions_parse_from_the_user_agent() {
        assert_eq!(
            agent_version("codex_cli_rs/0.177.3 (Arch Linux; x86_64) tty"),
            Some((0, 177, 3))
        );
        assert_eq!(agent_version("mock-codex/0"), Some((0, 0, 0)));
        assert_eq!(agent_version("x/1.2.3-alpha.1"), Some((1, 2, 3)));
        assert_eq!(agent_version("Codex Desktop"), None);
        assert!((0, 177, 3) < (0, 178, 0) && (0, 177, 3) < (1, 0, 0));
    }

    #[test]
    fn retry_hints_read_the_wait_after_in() {
        let hour = 3_600_000;
        assert_eq!(
            retry_hint("Try again in 2 days 3 hours 5 minutes."),
            Some(48 * hour + 3 * hour + 5 * 60_000)
        );
        assert_eq!(retry_hint("Please try again in 20s."), Some(20_000));
        assert_eq!(retry_hint("try again in 1h 5m"), Some(hour + 300_000));
        assert_eq!(retry_hint("Try again at 5:00 PM."), None);
        assert_eq!(
            retry_hint("Try again in 99999999999999999999 days."),
            Some(crate::harness::UNUSABLE_RETRY_AFTER_MS),
            "an oversized wait is unusable, never absent"
        );
        assert_eq!(retry_hint("You've hit your usage limit."), None);
    }

    #[test]
    fn provider_errors_classify_through_the_shared_classifier() {
        use akort_proto::v1::ErrorClass;
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let signal = |info: Value, message: &str| {
            provider_signal(&json!({ "message": message, "codexErrorInfo": info }), now)
        };
        let classed = |signal: Option<ProviderSignal>| signal.map(|s| crate::harness::classify(&s));

        let weekly = signal(
            json!("usageLimitExceeded"),
            "You've hit your usage limit. Try again in 2 days 3 hours.",
        )
        .unwrap();
        assert_eq!(weekly.retry_after_ms, Some(51 * 3_600_000));
        assert_eq!(weekly.resets_at, Some(now + chrono::Duration::hours(51)));
        assert_eq!(
            crate::harness::classify(&weekly),
            ErrorClass::MacroQuotaExhausted
        );
        let rate = signal(json!("rateLimitExceeded"), "Retry in 20s").unwrap();
        assert_eq!(rate.retry_after_ms, Some(20_000));
        assert_eq!(crate::harness::classify(&rate), ErrorClass::MicroRateLimit);
        assert_eq!(
            classed(signal(json!("unauthorized"), "bad key")),
            Some(ErrorClass::FatalConfig)
        );
        assert_eq!(
            classed(signal(json!("serverOverloaded"), "busy")),
            Some(ErrorClass::ProviderOutage)
        );
        assert_eq!(
            classed(signal(
                json!({ "httpConnectionFailed": { "httpStatusCode": null } }),
                "no route"
            )),
            Some(ErrorClass::TransientNetwork)
        );
        assert_eq!(
            classed(signal(
                json!({ "responseStreamDisconnected": { "httpStatusCode": 503 } }),
                "stream cut"
            )),
            Some(ErrorClass::ProviderOutage)
        );
        for not_the_provider in [
            "badRequest",
            "contextWindowExceeded",
            "sandboxError",
            "other",
        ] {
            assert_eq!(signal(json!(not_the_provider), "x"), None);
        }
        let completed = json!({ "status": "completed" });
        assert_eq!(turn_signal(&completed), None);
    }

    #[test]
    fn uris_and_record_names_stay_in_their_directory() {
        assert_eq!(
            socket_path("unix:///run/akort/codex/i/app.sock"),
            Some(PathBuf::from("/run/akort/codex/i/app.sock"))
        );
        let id = "0190abcd-0000-7000-8000-0123456789ab";
        let socket = Path::new("/s/agent-home/a/cx/0123456789ab/app.sock");
        assert_eq!(
            HostAddress::parse(&host_uri(socket, id)),
            Some(HostAddress {
                socket: socket.to_path_buf(),
                instance_id: Some(id.into()),
            })
        );
        for forged in [
            "unix:///s/agent-home/a/cx/0123456789ab/app.sock#0190-other",
            "unix:///s/agent-home/a/xx/0123456789ab/app.sock#0190abcd-0000-7000-8000-0123456789ab",
            "unix:///s/agent-home/a/cx/../0123456789ab/app.sock#x-0123456789ab",
            "unix:///s/agent-home/a/cx/0123456789ab/other.sock#x-0123456789ab",
            "unix:///s/agent-home/a/cx/0123456789ab/app.sock#../0123456789ab",
        ] {
            assert_eq!(HostAddress::parse(forged), None, "{forged}");
        }
        assert_eq!(socket_path("unix://relative.sock"), None);
        assert_eq!(socket_path("ws://127.0.0.1:1"), None);
        assert_eq!(binding_file("bind:../x/y"), "bind____x_y.json");
        assert_eq!(
            changed_lines("--- a\n+++ b\n@@\n-old\n+new\n+more\n ctx\n"),
            3
        );
    }

    /// Home-pin tests drive a fake host that writes outside any sandbox, so they run it under the explicit override.
    fn uncontained() -> ContainmentPolicy {
        ContainmentPolicy::new()
            .with_bwrap_binary("/nonexistent/bwrap")
            .with_allow_uncontained_local_workers(true)
    }

    fn agent_instance(daemon_state: &Path, agent_id: &str, id: &str) -> PathBuf {
        std::fs::create_dir_all(daemon_state).unwrap();
        ensure_agent_home_dir(daemon_state, agent_id)
            .unwrap()
            .join(HOSTS_DIR)
            .join(id)
    }

    /// A contained host `id` of `agent_id`: its socket dir in the agent's home, its records in `launcher`'s state dir.
    fn contained_instance(
        launcher: &CodexLauncher,
        agent_id: &str,
        id: &str,
    ) -> (HostDirs, String) {
        let socket_dir = agent_instance(&launcher.config.daemon_state(), agent_id, id);
        std::fs::create_dir_all(&socket_dir).unwrap();
        let uri = host_uri(&socket_dir.join(SOCKET_FILE), id);
        (launcher.locate(&uri).unwrap(), uri)
    }

    fn worktree_spec(root: &Path, env: BTreeMap<String, String>) -> LaunchSpec {
        let cwd = root.join("wt");
        std::fs::create_dir_all(&cwd).unwrap();
        LaunchSpec {
            cwd,
            env,
            ..LaunchSpec::default()
        }
    }

    fn codex_fixture(
        dir: &crate::harness::session_store::test_support::TempDir,
        env: impl IntoIterator<Item = (&'static str, String)>,
    ) -> (CodexAppServer, CodexConfig) {
        let mut config = CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: dir.0.join("codex-state"),
            env: BTreeMap::new(),
            ..CodexConfig::default()
        };
        config
            .env
            .extend(env.into_iter().map(|(key, value)| (key.to_owned(), value)));
        let app = CodexAppServer::new(Arc::new(ProcfsHost), config.clone());
        (app, config)
    }

    struct TestProxy;

    impl crate::routing::cliproxy::ProxyReader for TestProxy {
        fn auth_files<'a>(
            &'a self,
            _base_url: &'a str,
            _secret_ref: &'a str,
        ) -> crate::Io<
            'a,
            Result<
                Vec<crate::routing::cliproxy::AuthFile>,
                crate::routing::cliproxy::CliProxyError,
            >,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    async fn register_local_codex(state_dir: &Path, user: &Path, account_id: &str) -> PathBuf {
        std::fs::create_dir_all(state_dir).unwrap();
        let pool =
            crate::routing::accounts::AccountPool::new(state_dir, Some(user), Arc::new(TestProxy))
                .unwrap();
        let home = pool.prepare_local_home("codex", account_id).unwrap();
        let mut conn =
            rusqlite::Connection::open(state_dir.join(crate::storage::DATABASE_FILE)).unwrap();
        crate::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        pool.register(
            &conn,
            &crate::routing::accounts::NewAccount {
                account_id: account_id.into(),
                provider: "codex".into(),
                provider_account_id: format!("org-{account_id}"),
                priority: 0,
                binding: crate::routing::accounts::Binding::Local {
                    home_path: home.clone(),
                },
            },
            1,
        )
        .await
        .unwrap();
        home
    }

    #[tokio::test]
    async fn prepare_refuses_live_codex_symlink_into_codex_home() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let config_home = dir.0.join("codex-isolated");
        std::fs::create_dir_all(config_home.join("sub")).unwrap();
        std::os::unix::fs::symlink(config_home.join("sub"), user.join(".codex")).unwrap();
        let (app, _config) = codex_fixture(&dir, [("HOME", user.display().to_string())]);
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let spec = LaunchSpec {
            env: [
                ("HOME".into(), user.display().to_string()),
                ("CODEX_HOME".into(), config_home.display().to_string()),
            ]
            .into(),
            ..LaunchSpec::default()
        };
        let refused = app.prepare(&key, &spec).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_live_pin_blocks_a_new_host_until_its_pid_is_proven_exited() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-pin");
        let pinned = PinnedHome::Live {
            home: dir.0.join("home-a"),
            pid: 4242,
            start_identity: "start-a".into(),
        };
        for liveness in [Liveness::Alive, Liveness::Unknown] {
            let launcher = CodexLauncher {
                config: CodexConfig {
                    binary: PathBuf::from("/bin/true"),
                    state_dir: dir.0.join("state"),
                    ..CodexConfig::default()
                },
                host: Arc::new(FixedHost(liveness)),
                account_homes: Mutex::new(HashMap::from([("acct".into(), pinned.clone())])),
                contexts: Mutex::new(HashMap::new()),
            };
            let refused = launcher.start("acct", "inst").await;
            assert!(
                matches!(&refused, Err(PoolError::Launch(msg)) if msg.contains("live-pinned")),
                "{liveness:?}: {:?}",
                refused.err()
            );
            assert_eq!(launcher.account_homes.lock().get("acct"), Some(&pinned));
            assert!(!dir.0.join("state/inst").exists(), "{liveness:?}");
        }
        let launcher = CodexLauncher {
            config: CodexConfig::default(),
            host: Arc::new(FixedHost(Liveness::Exited)),
            account_homes: Mutex::new(HashMap::from([("acct".into(), pinned)])),
            contexts: Mutex::new(HashMap::new()),
        };
        let mut homes = launcher.account_homes.lock();
        assert!(launcher.refuse_live_pin(&mut homes, "acct").is_ok());
        assert_eq!(
            homes.get("acct"),
            Some(&PinnedHome::Prepared(dir.0.join("home-a")))
        );
    }

    #[tokio::test]
    async fn codex_launcher_start_refuses_live_claude_symlink_into_instance_dir() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("codex-state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let instance = agent_instance(&state_dir, "a1", "inst");
        std::fs::create_dir_all(instance.join("sub")).unwrap();
        std::os::unix::fs::symlink(instance.join("sub"), user.join(".claude")).unwrap();
        let launcher = CodexLauncher::new(
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir,
                env: [("HOME".into(), user.display().to_string())].into(),
                containment: uncontained(),
                ..CodexConfig::default()
            },
            Arc::new(ProcfsHost),
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let slot = host_slot("acct", "a1");
        let context = launcher
            .host_context(&key, &worktree_spec(&dir.0, BTreeMap::new()))
            .unwrap();
        launcher.contexts.lock().insert(slot.clone(), context);
        let refused = launcher.start(&slot, "inst").await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
            "{:?}",
            refused.err()
        );
    }

    #[tokio::test]
    async fn codex_home_symlink_into_live_codex_home_is_refused() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        let live = user.join(".codex");
        std::fs::create_dir_all(live.join("sub")).unwrap();
        let isolated = dir.0.join("isolated");
        std::fs::create_dir_all(&isolated).unwrap();
        let linked = dir.0.join("linked");
        std::os::unix::fs::symlink(live.join("sub"), &linked).unwrap();
        let config = CodexConfig {
            state_dir: isolated.clone(),
            ..CodexConfig::default()
        };
        let launcher = CodexLauncher::new(config, Arc::new(ProcfsHost));
        let applied = launcher.resolve_and_verify_account_home(
            "acct",
            "acct",
            Some(&BTreeMap::from([
                ("HOME".into(), user.display().to_string()),
                (ENV_CODEX_HOME.into(), live.display().to_string()),
            ])),
            None,
        );
        assert!(
            matches!(&applied, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
            "{applied:?}"
        );
        let linked_env = launcher.resolve_and_verify_account_home(
            "acct",
            "acct",
            Some(&BTreeMap::from([
                ("HOME".into(), user.display().to_string()),
                (ENV_CODEX_HOME.into(), linked.display().to_string()),
            ])),
            None,
        );
        assert!(
            matches!(&linked_env, Err(PoolError::LaunchRefused(msg)) if msg.contains("is a symlink")),
            "{linked_env:?}"
        );
    }

    #[tokio::test]
    async fn production_layout_resolves_local_codex_account_home() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let home = register_local_codex(&state_dir, &user, "acct").await;
        let launcher = CodexLauncher::new(
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: state_dir.join("codex"),
                env: [("HOME".into(), user.display().to_string())].into(),
                ..CodexConfig::default()
            },
            Arc::new(ProcfsHost),
        );
        let resolved = launcher
            .resolve_and_verify_account_home(
                "acct",
                "acct",
                Some(&BTreeMap::from([(
                    "HOME".into(),
                    user.display().to_string(),
                )])),
                None,
            )
            .unwrap();
        assert_eq!(resolved, Some(home));
    }

    #[tokio::test]
    async fn production_layout_refuses_live_codex_symlink_into_registered_account_home() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let home = register_local_codex(&state_dir, &user, "acct").await;
        std::os::unix::fs::symlink(&home, user.join(".codex")).unwrap();
        let app = CodexAppServer::new(
            Arc::new(ProcfsHost),
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: state_dir.join("codex"),
                env: [("HOME".into(), user.display().to_string())].into(),
                ..CodexConfig::default()
            },
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let spec = LaunchSpec {
            env: [("HOME".into(), user.display().to_string())].into(),
            ..LaunchSpec::default()
        };
        let refused = app.prepare(&key, &spec).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn production_layout_refuses_swapped_codex_account_home_pin() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let home = register_local_codex(&state_dir, &user, "acct").await;
        std::fs::remove_dir(&home).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let app = CodexAppServer::new(
            Arc::new(ProcfsHost),
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: state_dir.join("codex"),
                env: [("HOME".into(), user.display().to_string())].into(),
                ..CodexConfig::default()
            },
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let spec = LaunchSpec {
            env: [("HOME".into(), user.display().to_string())].into(),
            ..LaunchSpec::default()
        };
        let refused = app.prepare(&key, &spec).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("was replaced")),
            "{refused:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn codex_launcher_start_passes_the_validated_codex_home_to_the_child() {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akcx-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&root).unwrap();
        let dir = crate::harness::session_store::test_support::TempDir(root);
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let home = register_local_codex(&state_dir, &user, "acct").await;
        let log = dir.0.join("child.log");
        let script = dir.0.join("fake-codex.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"CODEX_HOME=${CODEX_HOME:-}\" > \"$FAKE_LOG\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let launcher = CodexLauncher::new(
            CodexConfig {
                binary: script,
                state_dir: state_dir.join("codex"),
                env: [
                    ("HOME".into(), user.display().to_string()),
                    ("FAKE_LOG".into(), log.display().to_string()),
                ]
                .into(),
                startup_timeout: Duration::from_secs(2),
                containment: uncontained(),
                ..CodexConfig::default()
            },
            Arc::new(ProcfsHost),
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let slot = host_slot("acct", "a1");
        let env = BTreeMap::from([("HOME".to_owned(), user.display().to_string())]);
        let validated = launcher
            .resolve_and_verify_account_home("acct", &slot, Some(&env), None)
            .unwrap()
            .expect("resolved account home");
        assert_eq!(validated, home);
        let context = launcher
            .host_context(&key, &worktree_spec(&dir.0, env))
            .unwrap();
        launcher.contexts.lock().insert(slot.clone(), context);
        let started = launcher.start(&slot, "inst-1").await;
        assert!(started.is_err(), "{:?}", started.map(|_| ()));
        let logged = std::fs::read_to_string(&log).unwrap();
        assert_eq!(logged.trim(), format!("CODEX_HOME={}", validated.display()));
        assert!(
            state_dir.join("codex/inst-1").join(HOST_FILE).exists(),
            "the host's records live in the daemon-private state dir"
        );
        let socket_dir = agent_instance(&state_dir, "a1", "inst-1");
        assert!(
            socket_dir.is_dir(),
            "the socket dir lives in its agent's home"
        );
        for private in [HOST_FILE, BINDINGS_DIR, LOG_FILE] {
            assert!(
                !socket_dir.join(private).exists(),
                "{private} is never in the sandbox-writable socket dir"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reattach_refuses_pre_upgrade_host_record_without_codex_home() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let _home = register_local_codex(&state_dir, &user, "acct").await;
        let (app, config) = codex_fixture(&dir, [("HOME", user.display().to_string())]);
        let instance = config.state_dir.join("inst");
        write_host_record(&legacy(&instance), std::process::id(), None, None);
        let uri = socket_uri(&instance.join(SOCKET_FILE));
        let refused = app.supervisor.launcher().connect(&uri).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("CODEX_HOME")),
            "{:?}",
            refused.err()
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let binding = SessionBinding {
            resume_attempt_id: "resume".into(),
            session_gen: 1,
            session_bind_token: "tok".into(),
            control_channel_uri: Some(uri),
        };
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Mismatch)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reattach_refuses_host_record_pointing_to_live_codex_home() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        let live = user.join(".codex");
        std::fs::create_dir_all(&live).unwrap();
        let state_dir = dir.0.join("state");
        let _home = register_local_codex(&state_dir, &user, "acct").await;
        let (app, _config) = codex_fixture(&dir, [("HOME", user.display().to_string())]);
        let (dirs, uri) = contained_instance(app.supervisor.launcher(), "a1", "inst");
        write_host_record(&dirs, std::process::id(), Some(&live), Some("a1"));
        let refused = app.supervisor.launcher().connect(&uri).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(_))),
            "{:?}",
            refused.err()
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let binding = SessionBinding {
            resume_attempt_id: "resume".into(),
            session_gen: 1,
            session_bind_token: "tok".into(),
            control_channel_uri: Some(uri),
        };
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Mismatch)
        );
    }

    #[tokio::test]
    async fn relative_codex_home_is_refused() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(dir.0.join("state")).unwrap();
        let launcher = CodexLauncher::new(
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: dir.0.join("state/codex"),
                env: [("HOME".into(), user.display().to_string())].into(),
                ..CodexConfig::default()
            },
            Arc::new(ProcfsHost),
        );
        let refused = launcher.resolve_and_verify_account_home(
            "acct",
            "acct",
            Some(&BTreeMap::from([
                ("HOME".into(), user.display().to_string()),
                (ENV_CODEX_HOME.into(), "relative/codex".to_string()),
            ])),
            None,
        );
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("must be an absolute path")),
            "{refused:?}"
        );
    }

    #[cfg(target_os = "linux")]
    /// A host record for `acct`; `codex_home: None` is the pre-upgrade layout, `agent_id: None` the pre-containment one.
    fn write_host_record(
        dirs: &HostDirs,
        pid: u32,
        codex_home: Option<&Path>,
        agent_id: Option<&str>,
    ) {
        let instance = &dirs.meta;
        std::fs::create_dir_all(instance.join(BINDINGS_DIR)).unwrap();
        let record = HostRecord {
            socket: dirs
                .address
                .instance_id
                .as_ref()
                .map(|_| dirs.address.socket.clone()),
            pid,
            start_identity: ProcfsHost::start_identity(pid).expect("live pid"),
            account_key: "acct".into(),
            codex_home: codex_home.map(Path::to_path_buf),
            agent_id: agent_id.map(str::to_owned),
            contained: false,
            worktree: None,
        };
        std::fs::write(
            instance.join(HOST_FILE),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    /// A pre-containment host whose records sit beside its socket in `instance`.
    fn legacy(instance: &Path) -> HostDirs {
        HostDirs {
            address: HostAddress {
                socket: instance.join(SOCKET_FILE),
                instance_id: None,
            },
            meta: instance.to_path_buf(),
        }
    }

    #[cfg(target_os = "linux")]
    fn write_binding_record(instance: &Path, binding: &SessionBinding, thread_id: &str) {
        let record = BindingRecord {
            resume_attempt_id: binding.resume_attempt_id.clone(),
            session_gen: binding.session_gen,
            session_bind_token: binding.session_bind_token.clone(),
            control_channel_uri: binding.control_channel_uri.clone(),
            thread_id: Some(thread_id.into()),
            unbound: false,
        };
        std::fs::write(
            instance
                .join(BINDINGS_DIR)
                .join(binding_file(&binding.session_bind_token)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    /// A stand-in pre-upgrade host process, killed and reaped on drop.
    struct LegacyHost(std::process::Child);

    #[cfg(target_os = "linux")]
    impl LegacyHost {
        fn spawn() -> Self {
            Self(
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .unwrap(),
            )
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        /// Reaps the host once it exited, as init does for a host that outlived its daemon.
        fn reap(&mut self) {
            self.0.wait().unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for LegacyHost {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(target_os = "linux")]
    fn short_root() -> crate::harness::session_store::test_support::TempDir {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akcx-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&root).unwrap();
        crate::harness::session_store::test_support::TempDir(root)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_fallback_home_pinned_before_registration_is_refused_once_registered() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let app = CodexAppServer::new(
            Arc::new(ProcfsHost),
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: state_dir.join("codex"),
                env: [("HOME".into(), user.display().to_string())].into(),
                ..CodexConfig::default()
            },
        );
        let launcher = app.supervisor.launcher();
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let slot = host_slot("acct", "a1");
        std::fs::create_dir_all(&state_dir).unwrap();
        let (instance, uri) = contained_instance(launcher, "a1", "inst-1");
        let fallback = launcher
            .resolve_and_verify_account_home(
                "acct",
                &slot,
                None,
                Some(instance.address.socket_dir()),
            )
            .unwrap()
            .expect("fallback home");
        assert_eq!(
            fallback,
            agent_instance(&state_dir, "a1", "inst-1.home"),
            "the fallback home sits beside the socket dir, never inside it"
        );
        std::fs::create_dir_all(&fallback).unwrap();
        write_host_record(&instance, std::process::id(), Some(&fallback), Some("a1"));
        assert!(launcher.verify_reattach_dir(&instance, Some(&key)).is_ok());
        let other = crate::harness::session_store::test_support::key("a2", "codex", "acct");
        assert!(
            matches!(
                launcher.verify_reattach_dir(&instance, Some(&other)),
                Err(PoolError::LaunchRefused(msg)) if msg.contains("different agent")
            ),
            "another agent's host is never reattached"
        );

        register_local_codex(&state_dir, &user, "acct").await;
        let spec = LaunchSpec {
            env: [("HOME".into(), user.display().to_string())].into(),
            ..LaunchSpec::default()
        };
        let stale = |result: &Result<_, PoolError>| matches!(result, Err(PoolError::LaunchRefused(msg)) if msg.contains("not the registered Local home"));
        let resolved =
            launcher.resolve_and_verify_account_home("acct", &slot, Some(&spec.env), None);
        assert!(stale(&resolved), "{resolved:?}");
        let prepared = app.prepare(&key, &spec).await;
        assert!(
            matches!(&prepared, Err(PoolError::LaunchRefused(msg)) if msg.contains("not the registered Local home")),
            "{:?}",
            prepared.err()
        );
        let binding = SessionBinding {
            resume_attempt_id: "resume".into(),
            session_gen: 1,
            session_bind_token: "tok".into(),
            control_channel_uri: Some(uri.clone()),
        };
        let opened = app.spawn(&key, &spec, &binding).await;
        assert!(
            matches!(&opened, Err(PoolError::LaunchRefused(msg)) if msg.contains("not the registered Local home")),
            "{:?}",
            opened.err()
        );
        assert!(launcher.verify_reattach_dir(&instance, Some(&key)).is_err());
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Mismatch),
            "the still-live fallback host is never reattached"
        );

        let conn =
            rusqlite::Connection::open(state_dir.join(crate::storage::DATABASE_FILE)).unwrap();
        crate::routing::accounts::disable(&conn, "acct", 2).unwrap();
        let disabled =
            launcher.resolve_and_verify_account_home("acct", &slot, Some(&spec.env), None);
        assert!(
            matches!(&disabled, Err(PoolError::LaunchRefused(msg)) if msg.contains("disabled")),
            "{disabled:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn same_adapter_launches_on_registered_home_after_old_fallback_host_exits() {
        let dir = short_root();
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let log = dir.0.join("child.log");
        let script = dir.0.join("fake-codex.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"CODEX_HOME=${CODEX_HOME:-}\" > \"$FAKE_LOG\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let app = CodexAppServer::new(
            Arc::new(ProcfsHost),
            CodexConfig {
                binary: script,
                state_dir: state_dir.join("codex"),
                env: [
                    ("HOME".into(), user.display().to_string()),
                    ("FAKE_LOG".into(), log.display().to_string()),
                ]
                .into(),
                startup_timeout: Duration::from_secs(2),
                containment: uncontained(),
                ..CodexConfig::default()
            },
        );
        let launcher = app.supervisor.launcher();
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let slot = host_slot("acct", "a1");
        std::fs::create_dir_all(&state_dir).unwrap();
        let (instance, _) = contained_instance(launcher, "a1", "old");
        let fallback = launcher
            .resolve_and_verify_account_home(
                "acct",
                &slot,
                None,
                Some(instance.address.socket_dir()),
            )
            .unwrap()
            .expect("fallback home");
        std::fs::create_dir_all(&fallback).unwrap();
        let mut old = LegacyHost::spawn();
        write_host_record(&instance, old.pid(), Some(&fallback), Some("a1"));
        assert!(launcher.verify_reattach_dir(&instance, Some(&key)).is_ok());

        let home = register_local_codex(&state_dir, &user, "acct").await;
        let plain = BTreeMap::from([("HOME".to_owned(), user.display().to_string())]);
        let mut explicit = plain.clone();
        explicit.insert(ENV_CODEX_HOME.into(), home.display().to_string());
        for (env, reason) in [
            (&plain, "not the registered Local home"),
            (&explicit, "already bound to a different CODEX_HOME"),
        ] {
            let refused = launcher.resolve_and_verify_account_home("acct", &slot, Some(env), None);
            assert!(
                matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains(reason)),
                "{refused:?}"
            );
            let spec = LaunchSpec {
                env: env.clone(),
                ..LaunchSpec::default()
            };
            let prepared = app.prepare(&key, &spec).await;
            assert!(
                matches!(&prepared, Err(PoolError::LaunchRefused(msg)) if msg.contains(reason)),
                "{prepared:?}"
            );
        }
        assert!(
            !log.exists(),
            "no host starts while the fallback host lives"
        );

        old.0.kill().unwrap();
        old.reap();
        for env in [&plain, &explicit] {
            assert_eq!(
                launcher
                    .resolve_and_verify_account_home("acct", &slot, Some(env), None)
                    .unwrap(),
                Some(home.clone())
            );
        }
        let spec = worktree_spec(&dir.0, plain);
        let started = app.prepare(&key, &spec).await;
        assert!(
            matches!(&started, Err(PoolError::Launch(_))),
            "the fake host exits before listening: {started:?}"
        );
        let logged = std::fs::read_to_string(&log).unwrap();
        assert_eq!(logged.trim(), format!("CODEX_HOME={}", home.display()));
        assert!(
            launcher.account_homes.lock().get(&slot).is_none(),
            "a host that never became ready leaves no pin"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unverified_host_binding_reads_absent_only_once_its_host_exited() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-home");
        let (app, config) = codex_fixture(&dir, []);
        let instance = config.state_dir.join("inst");
        let mut host = LegacyHost::spawn();
        write_host_record(&legacy(&instance), host.pid(), None, None);
        let uri = socket_uri(&instance.join(SOCKET_FILE));
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let binding = SessionBinding {
            resume_attempt_id: "resume".into(),
            session_gen: 1,
            session_bind_token: "tok".into(),
            control_channel_uri: Some(uri.clone()),
        };
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Mismatch)
        );
        let other = crate::harness::session_store::test_support::key("a1", "codex", "other");
        host.0.kill().unwrap();
        host.reap();
        assert_eq!(
            app.reattach(&other, &binding).await,
            Err(ReattachRefused::Mismatch),
            "another account's binding is never proven gone by this host"
        );
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Absent)
        );
        assert!(
            app.supervisor.launcher().connect(&uri).await.is_err(),
            "the unverified host is never published"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_detached_terminate_unbinds_the_exact_binding_on_an_unverified_host() {
        let dir = short_root();
        let (app, config) = codex_fixture(&dir, []);
        let instance = config.state_dir.join("i");
        write_host_record(&legacy(&instance), std::process::id(), None, None);
        let socket = instance.join(SOCKET_FILE);
        let uri = socket_uri(&socket);
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let binding = SessionBinding {
            resume_attempt_id: "resume".into(),
            session_gen: 1,
            session_bind_token: "tok".into(),
            control_channel_uri: Some(uri.clone()),
        };
        write_binding_record(&instance, &binding, "thr-1");
        let launch = |external: &str| SessionLaunch {
            pid: None,
            start_identity: None,
            external_session_id: external.into(),
            control_channel_uri: Some(uri.clone()),
            session_bind_token: "tok".into(),
            process_group_token: None,
        };
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let (mut reader, mut write) = accept_ws(&listener).await;
            let ws::Message::Text(request) = ws::read_message(&mut reader, MAX_FRAME_BYTES)
                .await
                .unwrap()
            else {
                panic!("thread/loaded/list expected");
            };
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "thread/loaded/list");
            let answer = json!({ "id": request["id"], "result": { "data": ["thr-1"] } });
            write
                .write_all(&server_frame(&answer.to_string()))
                .await
                .unwrap();
        });

        let wrong = app.terminate(&launch("thr-other")).await;
        assert!(
            matches!(&wrong, Err(PoolError::BindingMismatch(_))),
            "{wrong:?}"
        );
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Mismatch)
        );
        assert_eq!(
            app.terminate(&launch("thr-1")).await,
            Ok(TerminateOutcome::Unbound)
        );
        tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("the fake host answered the one lookup")
            .unwrap();
        let unbound = read_record(
            &instance
                .join(BINDINGS_DIR)
                .join(binding_file(&binding.session_bind_token)),
        )
        .unwrap()
        .expect("durable unbind");
        assert!(unbound.unbound);
        assert_eq!(unbound.binding(), binding);
        assert_eq!(unbound.thread_id.as_deref(), Some("thr-1"));
        assert_eq!(
            app.terminate(&launch("thr-1")).await,
            Ok(TerminateOutcome::Unbound),
            "a repeated teardown reads the durable unbind without connecting"
        );
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Absent)
        );
    }

    #[cfg(target_os = "linux")]
    /// The Owner's recovery request for `key`'s current hold, then its pass.
    async fn owner_recover(
        hibernator: &crate::harness::hibernation::Hibernator,
        daemon: &crate::daemon::AkortDaemon,
        key: &SessionKey,
    ) -> crate::harness::hibernation::Reconciled {
        use crate::harness::session_store as store;
        let probe = key.clone();
        let hold_id = store::write(daemon, move |tx| {
            let hold_id = store::session_hold_id(tx, &probe).expect("hold id");
            let meta = tx.internal().agents.get_mut(&probe.agent_id).expect("meta");
            meta.owner_recovery
                .retain(|request| request.hold_id != hold_id);
            meta.owner_recovery
                .push(crate::state::OwnerRecovery { hold_id, claim: 0 });
            Ok(hold_id)
        })
        .await
        .unwrap();
        let held = key.clone();
        let (handle, process) = store::write(daemon, move |tx| {
            let handle = store::load(tx.sql, &held)?.expect("session");
            let process = store::session_process(tx, &held);
            Ok((handle, process))
        })
        .await
        .unwrap();
        hibernator
            .reconcile_held(
                handle,
                process,
                crate::harness::hibernation::HeldPass::OwnerRequested { hold_id },
            )
            .await
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pre_upgrade_warm_session_recovers_from_hold_after_owner_retirement() {
        use crate::harness::hibernation::{Hibernator, Reconciled};
        use crate::harness::session_store::{self as store, HandleState, test_support as ts};
        let dir = ts::TempDir::new("codex-upgrade");
        let clock = ts::clock();
        let daemon = ts::open(&dir, clock.clone());
        let codex = Arc::new(CodexAppServer::new(
            Arc::new(ProcfsHost),
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: dir.0.join("codex"),
                env: BTreeMap::new(),
                exit_grace: Duration::from_secs(5),
                ..CodexConfig::default()
            },
        ));
        let hibernator = Hibernator::new(
            daemon.clone(),
            Arc::new(crate::harness::memory::FakeSampler::new(10.0)),
            clock,
            Arc::new(ProcfsHost),
        )
        .with_adapter("codex", codex.clone());

        let mut exited = LegacyHost::spawn();
        let mut running = LegacyHost::spawn();
        let mut warm = Vec::new();
        for (agent, host) in [("gone", &exited), ("live", &running)] {
            let instance = dir.0.join("codex").join(agent);
            write_host_record(&legacy(&instance), host.pid(), None, None);
            let key = ts::key(agent, "codex", "acct");
            let mut handle = ts::handle(&key, HandleState::Warm);
            handle.resume_attempt_id = Some(format!("resume-{agent}"));
            handle.session_bind_token = Some(format!("tok-{agent}"));
            handle.control_channel_uri = Some(socket_uri(&instance.join(SOCKET_FILE)));
            ts::seed_agent(&daemon, agent, akort_proto::v1::AgentState::Waiting).await;
            let id = agent.to_owned();
            store::write(&daemon, move |tx| {
                let mut row = tx
                    .get::<akort_proto::v1::Agent>(&id)
                    .cloned()
                    .expect("agent");
                row.thread_id = format!("thread-{id}");
                tx.put(row);
                tx.internal().agents.entry(id).or_default();
                Ok(())
            })
            .await
            .unwrap();
            write_binding_record(
                &instance,
                &handle.binding().unwrap(),
                &format!("thr-{agent}"),
            );
            ts::seed(&daemon, handle).await;
            warm.push(key);
        }
        let (gone, live) = (warm[0].clone(), warm[1].clone());
        exited.0.kill().unwrap();
        exited.reap();

        let booted = hibernator.reconcile_on_boot().await.unwrap();
        for key in [&gone, &live] {
            assert!(
                booted.contains(&(key.clone(), Reconciled::RecoveryHold)),
                "{booted:?}"
            );
            assert_eq!(ts::get(&daemon, key).await.state, HandleState::RecoveryHold);
        }

        let recovered = owner_recover(&hibernator, &daemon, &gone).await;
        assert_ne!(recovered, Reconciled::RecoveryHold);
        assert_eq!(ts::get(&daemon, &gone).await.state, HandleState::Hibernated);

        assert_eq!(
            owner_recover(&hibernator, &daemon, &live).await,
            Reconciled::RecoveryHold,
            "a still-running unverified host keeps the hold"
        );
        assert_eq!(
            ts::get(&daemon, &live).await.state,
            HandleState::RecoveryHold
        );

        let uri = ts::get(&daemon, &live)
            .await
            .control_channel_uri
            .expect("uri");
        assert_eq!(
            codex.retire_unverified_host(&uri).await,
            Ok(TerminateOutcome::NotRunning)
        );
        running.reap();
        let recovered = owner_recover(&hibernator, &daemon, &live).await;
        assert_ne!(recovered, Reconciled::RecoveryHold);
        assert_eq!(ts::get(&daemon, &live).await.state, HandleState::Hibernated);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ordinary_owner_recovery_retires_live_pre_upgrade_codex_host_and_refuses_mismatch() {
        use crate::harness::hibernation::{Hibernator, Reconciled};
        use crate::harness::session_store::{self as store, HandleState, test_support as ts};
        enum Skew {
            None,
            Gen,
            Attempt,
            Account,
            VerifiedHome,
        }
        for (agent, loaded, skew, should_release) in [
            ("match", Some("ext-acct"), Skew::None, true),
            ("mismatch", Some("other-thread"), Skew::None, false),
            ("gen", None, Skew::Gen, false),
            ("attempt", None, Skew::Attempt, false),
            ("account", None, Skew::Account, false),
            ("verified", None, Skew::VerifiedHome, false),
        ] {
            let dir = short_root();
            let clock = ts::clock();
            let daemon = ts::open(&dir, clock.clone());
            let codex = Arc::new(CodexAppServer::new(
                Arc::new(ProcfsHost),
                CodexConfig {
                    binary: PathBuf::from("/bin/true"),
                    state_dir: dir.0.join("codex"),
                    env: BTreeMap::new(),
                    exit_grace: Duration::from_secs(5),
                    ..CodexConfig::default()
                },
            ));
            let hibernator = Hibernator::new(
                daemon.clone(),
                Arc::new(crate::harness::memory::FakeSampler::new(10.0)),
                clock,
                Arc::new(ProcfsHost),
            )
            .with_adapter("codex", codex.clone());

            let host = LegacyHost::spawn();
            let instance = dir.0.join("codex").join(agent);
            let verified_home = dir.0.join("verified-home");
            write_host_record(
                &legacy(&instance),
                host.pid(),
                matches!(skew, Skew::VerifiedHome).then_some(verified_home.as_path()),
                None,
            );
            let socket = instance.join(SOCKET_FILE);
            let uri = socket_uri(&socket);
            let account = match skew {
                Skew::Account => "other-acct",
                _ => "acct",
            };
            let key = ts::key(agent, "codex", account);
            let mut handle = ts::handle(&key, HandleState::Warm);
            handle.resume_attempt_id = Some(format!("resume-{agent}"));
            handle.session_bind_token = Some(format!("tok-{agent}"));
            handle.control_channel_uri = Some(uri.clone());
            let external = handle.external_session_id.clone().expect("external id");
            let binding = handle.binding().unwrap();
            ts::seed_agent(&daemon, agent, akort_proto::v1::AgentState::Waiting).await;
            let id = agent.to_owned();
            store::write(&daemon, move |tx| {
                let mut row = tx
                    .get::<akort_proto::v1::Agent>(&id)
                    .cloned()
                    .expect("agent");
                row.thread_id = format!("thread-{id}");
                tx.put(row);
                tx.internal().agents.entry(id).or_default();
                Ok(())
            })
            .await
            .unwrap();
            let mut stored_binding = binding.clone();
            match skew {
                Skew::Gen => stored_binding.session_gen += 1,
                Skew::Attempt => stored_binding.resume_attempt_id.push_str("-stale"),
                _ => {}
            }
            write_binding_record(&instance, &stored_binding, &external);
            ts::seed(&daemon, handle).await;

            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let expects_lookup = loaded.is_some();
            let peer = tokio::spawn(async move {
                let Some(loaded) = loaded else {
                    let _ = listener.accept().await;
                    panic!("a refused recovery never connects");
                };
                let (mut reader, mut write) = accept_ws(&listener).await;
                let ws::Message::Text(request) = ws::read_message(&mut reader, MAX_FRAME_BYTES)
                    .await
                    .unwrap()
                else {
                    panic!("thread/loaded/list expected");
                };
                let request: Value = serde_json::from_str(&request).unwrap();
                assert_eq!(request["method"], "thread/loaded/list");
                let answer = json!({ "id": request["id"], "result": { "data": [loaded] } });
                write
                    .write_all(&server_frame(&answer.to_string()))
                    .await
                    .unwrap();
            });

            let booted = hibernator.reconcile_on_boot().await.unwrap();
            assert!(
                booted.contains(&(key.clone(), Reconciled::RecoveryHold)),
                "{agent}: {booted:?}"
            );
            assert_eq!(
                ts::get(&daemon, &key).await.state,
                HandleState::RecoveryHold
            );
            assert!(
                !codex
                    .sessions
                    .lock()
                    .contains_key(&binding.session_bind_token),
                "{agent}: an unverified host is never published into the supervisor"
            );

            let recovered = owner_recover(&hibernator, &daemon, &key).await;
            if expects_lookup {
                tokio::time::timeout(Duration::from_secs(10), peer)
                    .await
                    .expect("the fake host answered the one lookup")
                    .unwrap();
            } else {
                assert!(!peer.is_finished(), "{agent}: refused before connecting");
                peer.abort();
            }
            let path = instance
                .join(BINDINGS_DIR)
                .join(binding_file(&binding.session_bind_token));
            let stored = read_record(&path).unwrap().expect("binding record");
            assert_eq!(stored.binding(), stored_binding);
            assert!(
                !codex
                    .sessions
                    .lock()
                    .contains_key(&binding.session_bind_token),
                "{agent}: the legacy host is still not published"
            );
            if should_release {
                assert_ne!(
                    recovered,
                    Reconciled::RecoveryHold,
                    "{agent}: {recovered:?}"
                );
                assert_eq!(ts::get(&daemon, &key).await.state, HandleState::Hibernated);
                assert!(stored.unbound, "{agent}: ordinary owner recovery unbinds");
                assert_eq!(stored.thread_id.as_deref(), Some(external.as_str()));
            } else {
                assert_eq!(
                    recovered,
                    Reconciled::RecoveryHold,
                    "{agent}: {recovered:?}"
                );
                assert_eq!(
                    ts::get(&daemon, &key).await.state,
                    HandleState::RecoveryHold
                );
                assert!(
                    !stored.unbound,
                    "{agent}: a mismatched host keeps the binding"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn contained_host_is_supervised_by_shim() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::OnceLock;

        let policy = ContainmentPolicy::new();
        if crate::containment::probe_containment_available(&policy).is_err() {
            return;
        }
        static SHIM: OnceLock<PathBuf> = OnceLock::new();
        let shim_binary = SHIM
            .get_or_init(|| {
                if let Some(path) = std::env::var_os(akort_shim::ENV_SHIM_BIN) {
                    let path = PathBuf::from(path);
                    assert!(path.is_file(), "AKORT_SHIM_BIN {path:?} is not a file");
                    return std::fs::canonicalize(&path).unwrap_or(path);
                }
                let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
                let output = std::process::Command::new(cargo)
                    .args(["build", "-p", "akort-shim", "--message-format=json"])
                    .stderr(Stdio::inherit())
                    .output()
                    .expect("run cargo build for akort-shim");
                assert!(output.status.success(), "cargo build -p akort-shim failed");
                let built = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|msg| msg["reason"] == "compiler-artifact")
                    .filter(|msg| msg["target"]["name"] == "akort-shim")
                    .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
                    .next_back()
                    .expect("cargo reported no akort-shim executable");
                std::fs::canonicalize(&built).unwrap_or(built)
            })
            .clone();

        let dir = short_root();
        let state_dir = dir.0.join("s");
        let worktree = dir.0.join("w");
        let bin = dir.0.join("bin");
        for path in [&state_dir, &worktree, &bin] {
            std::fs::create_dir_all(path).unwrap();
        }
        let mock_codex = bin.join("codex");
        std::fs::write(
            &mock_codex,
            include_str!("../../../tests/provider_adapters_e2e/fixtures/codex/mock-app-server.py"),
        )
        .unwrap();
        std::fs::set_permissions(&mock_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let launcher = CodexLauncher::new(
            CodexConfig {
                binary: mock_codex,
                state_dir: state_dir.join("codex"),
                daemon_state_dir: Some(state_dir.clone()),
                containment: policy.with_extra_ro_path(&bin),
                shim_binary: Some(shim_binary),
                ..CodexConfig::default()
            },
            Arc::new(ProcfsHost),
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let slot = host_slot("acct", "a1");
        let context = launcher
            .host_context(&key, &worktree_spec(&worktree, BTreeMap::new()))
            .unwrap();
        launcher.contexts.lock().insert(slot.clone(), context);
        let started = launcher
            .start(&slot, "inst-shim")
            .await
            .expect("contained codex host starts under akort-shim");
        let record = CodexLauncher::record_of(&started.handle.dirs.meta).expect("host record");
        assert!(record.contained);
        let host_pid = record.pid;
        let cmdline = std::fs::read(format!("/proc/{host_pid}/cmdline")).expect("host cmdline");
        let first_arg = cmdline
            .split(|&b| b == 0)
            .next()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        assert!(
            Path::new(&first_arg)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(akort_shim::BINARY_NAME)),
            "expected akort-shim host pid {host_pid}, got cmdline {first_arg:?}"
        );

        let bwrap_child = std::fs::read_dir("/proc")
            .expect("read /proc")
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .find(|&pid| {
                let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
                    return false;
                };
                let ppid = status
                    .lines()
                    .find_map(|line| line.strip_prefix("PPid:"))
                    .and_then(|rest| rest.trim().parse::<u32>().ok());
                if ppid != Some(host_pid) {
                    return false;
                }
                let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
                comm.trim() == "bwrap"
            });
        assert!(
            bwrap_child.is_some(),
            "expected a bwrap child whose PPid equals akort-shim pid {host_pid}"
        );

        launcher
            .stop(&started.handle)
            .await
            .expect("stop shim-supervised codex host");
        let sockets = akort_shim::client::ShimClient::list(&state_dir.join(akort_shim::SHIMS_DIR))
            .expect("list shim sockets");
        assert!(
            sockets.is_empty(),
            "shim socket should be cleaned up: {sockets:?}"
        );
    }

    #[test]
    fn thread_config_disables_multi_agent_and_read_only_freeform_patch() {
        let base_mcp = json!({
            "mcp_servers.akort.command": "/opt/akort-mcp-bridge",
            "mcp_servers.akort.args": ["stdio", "/tmp/mcp.sock"],
            "mcp_servers.akort.env": { ENV_AGENT_TOKEN: "tok" },
        });
        let coding = thread_config(Some(base_mcp.clone()), Some(CanonicalRole::Implementer));
        assert_eq!(coding["mcp_servers.akort.command"], "/opt/akort-mcp-bridge");
        assert_eq!(coding["features.multi_agent"], false);
        assert!(coding.get("features.apply_patch_freeform").is_none());

        let bare = thread_config(None, None);
        assert_eq!(bare, json!({ "features.multi_agent": false }));

        for role in [
            CanonicalRole::Researcher,
            CanonicalRole::Reviewer,
            CanonicalRole::SpecReviewer,
            CanonicalRole::Watcher,
        ] {
            let ro = thread_config(Some(base_mcp.clone()), Some(role));
            assert_eq!(ro["features.multi_agent"], false, "{role:?}");
            assert_eq!(ro["features.apply_patch_freeform"], false, "{role:?}");
            assert_eq!(ro["mcp_servers.akort.command"], "/opt/akort-mcp-bridge");
        }
    }

    #[test]
    fn sandbox_grants_ro_state_file_for_folders_manifest() {
        let dir = crate::harness::session_store::test_support::TempDir::new("codex-manifest");
        let state_dir = dir.0.join("state");
        let worktree = dir.0.join("wt");
        let socket_dir = dir.0.join("sock");
        let codex_home = dir.0.join("codex-home");
        for p in [&state_dir, &worktree, &socket_dir, &codex_home] {
            std::fs::create_dir_all(p).unwrap();
        }
        let manifest = state_dir.join("launch_context/folders-a1.json");
        let launcher = CodexLauncher::new(
            CodexConfig {
                state_dir: state_dir.join("codex"),
                ..CodexConfig::default()
            },
            Arc::new(ProcfsHost),
        );
        let key = crate::harness::session_store::test_support::key("a1", "codex", "acct");
        let env = BTreeMap::from([(
            ENV_FOLDERS_MANIFEST.to_owned(),
            manifest.to_string_lossy().into_owned(),
        )]);
        let ctx = launcher
            .host_context(&key, &worktree_spec(&worktree, env))
            .unwrap();
        let sandbox = launcher
            .sandbox(&ctx, &state_dir, &socket_dir, &codex_home)
            .unwrap();
        assert_eq!(sandbox.ro_state_files, vec![manifest.clone()]);
        assert_eq!(
            sandbox
                .extra_env
                .get(ENV_FOLDERS_MANIFEST)
                .map(String::as_str),
            Some(manifest.to_string_lossy().as_ref())
        );
    }
}
