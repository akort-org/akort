//! Agent Client Protocol runtimes on detached FIFO-backed hosts that outlive akortd (see `AcpLauncher`).

mod account_home;
mod agent_process;
mod binary;
mod conn;
mod covers;
mod fifo;
mod host_files;
mod host_start;
mod identity;
mod isolation;
mod launcher;
mod lifecycle;
mod login;
mod models;
mod permissions;
#[cfg(all(test, target_os = "linux"))]
mod placement_tests;
pub mod provider;
mod reconnect;
mod runtime;
#[cfg(all(test, unix))]
mod session_test_support;
#[cfg(all(test, unix))]
mod test_support;
#[cfg(test)]
mod tests;
mod tool_results;
mod turns;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use akort_daemon_containment::containment::{ContainmentPolicy, ENV_AGENT_TOKEN, ENV_MCP_SOCK};
use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::session::ProviderSignal;
use akort_daemon_kernel::usage::{CallUsage, SampleSession, UsageSample};
use akort_providers::Observed;
use akort_providers::agent_endpoint::agent_mcp_endpoint;
pub(crate) use akort_providers::failure::{Failure, provider_signal, wait_ms};
use akort_providers::permission::PermissionBroker;
use akort_providers::pool::{
    AccountStamp, CancelOutcome, LaunchSpec, PoolError, Prepared, ReattachRefused, Reattached,
    RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome,
    ToolCallEvent, TurnAccepted, TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile,
    TurnRequest, in_process_launch, terminate_verified,
};
use akort_providers::replay::render_replay;
use akort_providers::sandbox_launch::contained_launch_error;
use akort_providers::shared_host::{
    DurableBinding, HostBinding, HostInstance, HostLauncher, HostLookup, HostProof, Retired,
    SharedHostSupervisor, StartedHost, UnbindProof,
};
use akort_providers::shim::McpBridge;

use account_home::ManagedHosts;
pub use account_home::ManagedLaunch;
use agent_process::AgentProcess;
pub use binary::BinaryLookup;
#[cfg(test)]
use conn::handle_message;
use conn::{read_loop, request_id, session_slot, shared_slot};
pub use covers::Desktop;
use host_files::{
    BINDINGS_FILE, FOLDER_LOCKS, HOST_FILE, HostFolder, HostRoot, uri_of, write_durably,
};
use host_start::{HostStart, NextStart};
pub use isolation::KeyringIsolation;
pub use launcher::AcpLauncher;
use permissions::OpenAsk;
use reconnect::{Recovery, cancel_notification};
pub use runtime::{AcpRuntime, AntigravityAcp};
use tool_results::ToolBook;
#[cfg(test)]
use turns::rpc_signal;
use turns::{announce, finish, forward_update, prompt_blocks, provider_model, pump, settle_all};

const PROTOCOL_VERSION: u64 = 1;
const STDIN_FIFO: &str = "stdin";
const STDOUT_FIFO: &str = "stdout";
const STDERR_FILE: &str = "stderr.log";
const META_BIND_TOKEN: &str = "akort/sessionBindToken";

/// Launch settings for one ACP agent binary; `adapter_key` names the registration (`antigravity`, later `acp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpConfig {
    pub adapter_key: &'static str,
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Daemon state dir that owns `acp-hosts/`; `prepare` refuses without it.
    pub state_dir: Option<PathBuf>,
    /// The stdio MCP bridge handed to every session as `mcpServers`; `None` gives sessions no MCP server.
    pub mcp_bridge: Option<McpBridge>,
    /// Bound on handshake, `session/new` and `session/load`; prompts are unbounded.
    pub request_timeout: Duration,
    /// How long a SIGTERMed host this daemon started may take to exit before it is SIGKILLed.
    pub term_grace: Duration,
    /// How long a cancelled prompt may take to answer before the cancel is reported as unproven.
    pub cancel_deadline: Duration,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            adapter_key: "antigravity",
            binary: PathBuf::from("agy"),
            args: vec!["acp".into()],
            env: BTreeMap::new(),
            state_dir: None,
            mcp_bridge: None,
            request_timeout: Duration::from_secs(30),
            term_grace: Duration::from_secs(5),
            cancel_deadline: Duration::from_secs(10),
        }
    }
}

/// What the `initialize` handshake negotiated, persisted in `host.json` for reconnecting daemons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpCapabilities {
    pub load_session: bool,
    pub multiplex_sessions: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HostRecord {
    pid: u32,
    start_identity: String,
    capabilities: AcpCapabilities,
    launch: HostStart,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BindingRecord {
    resume_attempt_id: String,
    session_gen: i64,
    session_bind_token: String,
    #[serde(deserialize_with = "Option::deserialize")]
    control_channel_uri: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    external_session_id: Option<String>,
    /// Set once by a proven unbind and never cleared: the only proof that this binding is over.
    unbound: bool,
}

impl BindingRecord {
    fn of(binding: &SessionBinding) -> Self {
        Self {
            resume_attempt_id: binding.resume_attempt_id.clone(),
            session_gen: binding.session_gen,
            session_bind_token: binding.session_bind_token.clone(),
            control_channel_uri: binding.control_channel_uri.clone(),
            external_session_id: None,
            unbound: false,
        }
    }

    fn host_binding(&self) -> HostBinding {
        HostBinding {
            binding: SessionBinding {
                resume_attempt_id: self.resume_attempt_id.clone(),
                session_gen: self.session_gen,
                session_bind_token: self.session_bind_token.clone(),
                control_channel_uri: self.control_channel_uri.clone(),
            },
            external_session_id: self.external_session_id.clone(),
        }
    }
}

/// One live ACP host connection; dropping it detaches from (never stops) the agent.
pub struct AcpHost {
    dir: PathBuf,
    record: HostRecord,
    conn: Arc<Conn>,
    child: Mutex<Option<AgentProcess>>,
    /// Set only on a host this connection found running.
    recovery: Option<Recovery>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for AcpHost {
    fn drop(&mut self) {
        for task in self.tasks.lock().drain(..) {
            task.abort();
        }
    }
}

impl AcpHost {
    pub fn capabilities(&self) -> AcpCapabilities {
        self.record.capabilities
    }

    fn uri(&self) -> String {
        uri_of(&self.dir)
    }
}

/// Why a request got no result: the agent answered with a JSON-RPC error, or the host went away first.
#[derive(Debug, Clone)]
enum RpcFailure {
    Rejected(Value),
    Lost(String),
}

impl RpcFailure {
    fn into_pool(self, method: &str) -> PoolError {
        let detail = match self {
            Self::Rejected(error) => error.to_string(),
            Self::Lost(reason) => reason,
        };
        PoolError::Launch(format!("acp: {method}: {detail}"))
    }
}

/// What a request asked, so the reader can apply its answer to session state in wire order, before waking the caller.
enum Call {
    SessionNew,
    SessionLoad { session_id: String },
    Prompt { session_id: String },
    Other,
}

/// An answer as the reader saw it; `models` is, for a prompt, every model the agent reported running it, else empty.
struct Reply {
    outcome: Result<Value, RpcFailure>,
    models: Vec<String>,
}

/// The models an in-flight prompt's output ran under, observed by the reader in wire order.
#[derive(Default)]
struct PromptObservation {
    models: Vec<String>,
    /// Output arrived while the session reported no model, so no model may be attributed to the prompt.
    saw_unattributed_output: bool,
}

impl PromptObservation {
    fn ran_under(&mut self, model: &str) {
        match model.is_empty() {
            true => self.saw_unattributed_output = true,
            false if !self.models.iter().any(|seen| seen == model) => {
                self.models.push(model.to_owned())
            }
            false => {}
        }
    }
}

struct Pending {
    call: Call,
    waiter: oneshot::Sender<Reply>,
}

/// The JSON-RPC connection: writer, pending requests and the sessions whose updates it routes.
struct Conn {
    dir: PathBuf,
    writer: tokio::sync::Mutex<fifo::Sender>,
    pending: Mutex<HashMap<String, Pending>>,
    sessions: Mutex<HashMap<String, Arc<AcpSession>>>,
    /// The model the agent last reported per session id, kept by the reader in wire order and empty once withdrawn; never the requested model.
    models: Mutex<HashMap<String, String>>,
    /// Per session id with a `session/prompt` in flight (ACP allows one), registered before the request is written.
    observations: Mutex<HashMap<String, PromptObservation>>,
    observer: Option<Arc<dyn TurnObserver>>,
    permissions: Option<Arc<dyn PermissionBroker>>,
    broker_missing_logged: AtomicBool,
    closed: Mutex<Option<String>>,
    /// Shared by every connection to `dir`, see [`FOLDER_LOCKS`].
    bindings_lock: Arc<Mutex<()>>,
}

/// Whom an adapter reports to and whom it asks.
#[derive(Clone, Default)]
struct Wiring {
    observer: Option<Arc<dyn TurnObserver>>,
    permissions: Option<Arc<dyn PermissionBroker>>,
}

struct Queued {
    attempt: TurnAttempt,
    cancel_requested: bool,
}

/// A prompt this daemon handed to the agent; `prompt_id` is its JSON-RPC request id and the turn's provider identity.
struct Delivered {
    attempt: TurnAttempt,
    accepted: TurnAccepted,
    prompt_id: String,
    /// Set once, by the call that settles the attempt.
    evidence: Option<Evidence>,
}

/// How an attempt settled, and whether the agent itself said so.
#[derive(Debug, Clone)]
enum Evidence {
    /// The agent answered the prompt, with a stop reason or an error.
    Provider(TurnOutcome),
    /// The prompt was dropped from the queue before it was ever sent.
    NeverSent,
    /// The connection or session went away, which says nothing about the prompt.
    Unproven,
}

#[derive(Default)]
struct Book {
    delivered: HashMap<String, Delivered>,
    queue: VecDeque<Queued>,
    running: Option<TurnAttempt>,
    /// Asks of the running turn by request id, as JSON text.
    asks: BTreeMap<String, OpenAsk>,
    /// Calls of the running turn.
    tools: ToolBook,
}

struct Prompt {
    attempt: TurnAttempt,
    id: String,
    blocks: Vec<Value>,
}

struct AcpSession {
    agent_id: String,
    session_gen: i64,
    external_session_id: String,
    book: Mutex<Book>,
    /// Serialises starting and finishing a prompt with writing a cancel, so a cancel only ever reaches the prompt it was decided for.
    progress: Arc<tokio::sync::Mutex<()>>,
    /// Woken whenever an attempt settles.
    settled: Notify,
    prompts: mpsc::UnboundedSender<Prompt>,
    /// The binding's identity, carried by every usage sample.
    identity: SampleSession,
}

impl AcpSession {
    /// The session and the queue its [`pump`] reads.
    fn new(
        agent_id: &str,
        external_session_id: &str,
        session_gen: i64,
        identity: SampleSession,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<Prompt>) {
        let (prompts, queue) = mpsc::unbounded_channel();
        let session = Self {
            agent_id: agent_id.to_owned(),
            session_gen,
            external_session_id: external_session_id.to_owned(),
            book: Mutex::default(),
            progress: Arc::default(),
            settled: Notify::new(),
            prompts,
            identity,
        };
        (Arc::new(session), queue)
    }
}
