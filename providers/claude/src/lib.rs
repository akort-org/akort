//! Official `claude` CLI: one contained `claude -p` stream-json subprocess per session, never PID-adopted.

#[cfg(all(test, unix))]
mod delivery_tests;
mod models;
pub mod provider;

#[cfg(unix)]
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::watch;
#[cfg(unix)]
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use akort_daemon_authz::authz::CanonicalRole;
#[cfg(unix)]
use akort_daemon_containment::containment::spawn_contained;
use akort_daemon_containment::containment::{
    ContainmentError, ContainmentMode, ContainmentPolicy, ENV_AGENT_TOKEN, NetworkMode, SpawnIo,
    WorkerSandboxSpec, agent_socket_dir, ensure_agent_home_dir, launch_contained,
};
use akort_daemon_containment::process::{ProcessHost, ProcfsHost};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind};
use akort_daemon_kernel::usage::{CallUsage, SampleSession, UsageSample};
use akort_providers::Observed;
use akort_providers::agent_endpoint::MCP_SOCKET_FILE;
use akort_providers::launch_env::ENV_FOLDERS_MANIFEST;
#[cfg(unix)]
use akort_providers::pool::StrayProcess;
use akort_providers::pool::role_is_read_only;
use akort_providers::pool::{
    LaunchSpec, NotRun, PoolError, Prepared, QuotaWindowSample, ReattachRefused, Reattached,
    RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome,
    ToolCallEvent, TurnAccepted, TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile,
    TurnRequest, redact_bearers, terminate_verified,
};
use akort_providers::replay::render_replay;
use akort_providers::sandbox_launch::{
    contained_launch_error, is_exec_failure, is_launcher_complaint, refuse_hidden_program,
};
#[cfg(unix)]
use akort_providers::shared_host::HostProof;
pub use akort_providers::shim::{EGRESS_SOCKET_FILE, McpBridge};
#[cfg(unix)]
pub(crate) use akort_providers::shim::{ensure_shims_dir, resolve_shim_binary};

const ENV_CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";
#[cfg(unix)]
const SHIM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the end of a session waits for the last words of what ran it.
const LAST_WORDS_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(unix)]
const SHIM_STREAM_CHANNEL_CAPACITY: usize = 256;
#[cfg(unix)]
const SHIM_INTERRUPT_TAG_PREFIX: &str = "__akort_interrupt:";

/// Launch settings for the `claude` CLI; spawn refuses without `state_dir` and `mcp_bridge`.
#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    pub binary: PathBuf,
    /// Daemon state dir that owns `agent-sockets/<agent_id>/mcp.sock`.
    pub state_dir: Option<PathBuf>,
    pub containment: ContainmentPolicy,
    pub mcp_bridge: Option<McpBridge>,
    /// Route traffic through `agent-sockets/<agent_id>/egress.sock`; otherwise the session is offline.
    pub egress_proxy: bool,
    /// The `akort-mcp-bridge` binary that runs the in-sandbox egress forwarder; `egress_proxy` refuses launches without it.
    pub bridge_path: Option<PathBuf>,
    pub extra_args: Vec<String>,
    /// How long a session may take to exit on stdin EOF before it is SIGTERMed.
    pub eof_grace: Duration,
    /// How long a SIGTERMed session may take to exit before it is SIGKILLed through its unreaped handle.
    pub term_grace: Duration,
    /// Optional `akort-shim` binary for reconnectable Pipe-mode supervision (Unix only).
    pub shim_binary: Option<PathBuf>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("claude"),
            state_dir: None,
            containment: ContainmentPolicy::new(),
            mcp_bridge: None,
            egress_proxy: false,
            bridge_path: None,
            extra_args: Vec::new(),
            eof_grace: Duration::from_secs(5),
            term_grace: Duration::from_secs(5),
            shim_binary: None,
        }
    }
}

pub struct ClaudeCli {
    host: Arc<dyn ProcessHost>,
    config: ClaudeConfig,
    observer: Option<Arc<dyn TurnObserver>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
}

impl Drop for ClaudeCli {
    fn drop(&mut self) {
        for session in self.sessions.get_mut().values() {
            session.abort_io_tasks();
        }
    }
}

/// One live `claude` process, keyed in [`ClaudeCli`] by its `session_bind_token`.
struct Session {
    agent_id: String,
    /// The launch's own identity; every usage sample carries it, never the live session's.
    identity: SampleSession,
    /// The model claude last reported in a session init; empty until reported.
    model: Mutex<String>,
    external_session_id: String,
    program: PathBuf,
    transport: SessionTransport,
    book: Mutex<TurnBook>,
    io_tasks: Mutex<Vec<JoinHandle<()>>>,
    mode: Option<ContainmentMode>,
    last_words: watch::Sender<LastWords>,
}

/// What tells a claude that ran from a launcher that could not start it.
#[derive(Debug, Default)]
struct LastWords {
    /// The launcher's shell wrote to stderr.
    complaint: bool,
    /// Anything reached stdout.
    spoke: bool,
    stdout_ended: bool,
    stderr_ended: bool,
}

enum SessionTransport {
    Direct {
        stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
        child: Box<tokio::sync::Mutex<Child>>,
    },
    #[cfg(unix)]
    Shim(Arc<ShimTransport>),
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReaderGate {
    Parked,
    Armed,
    Shutdown,
}

#[cfg(unix)]
#[derive(Debug, Clone)]
enum ShimExit {
    Exited { seq: u64, code: Option<i32> },
    Disconnected,
}

#[cfg(unix)]
enum ShimStreamEvent {
    Out {
        seq: u64,
        stream: akort_shim::StreamKind,
        more: bool,
        bytes: Vec<u8>,
    },
    Exited {
        seq: u64,
    },
    Disconnected(String),
}

#[cfg(unix)]
#[derive(Default)]
struct PendingStdinAcks {
    closed: bool,
    close_reason: Option<String>,
    waiters: HashMap<String, oneshot::Sender<Result<bool, String>>>,
}

#[cfg(unix)]
impl PendingStdinAcks {
    fn close(&mut self, reason: &str) {
        self.closed = true;
        if self.close_reason.is_none() {
            self.close_reason = Some(reason.to_owned());
        }
        let message = self
            .close_reason
            .as_deref()
            .unwrap_or("shim reader closed")
            .to_owned();
        for (_, tx) in self.waiters.drain() {
            let _ = tx.send(Err(message.clone()));
        }
    }
}

#[cfg(unix)]
struct PendingStdinCloseGuard {
    pending: Arc<Mutex<PendingStdinAcks>>,
}

#[cfg(unix)]
impl Drop for PendingStdinCloseGuard {
    fn drop(&mut self) {
        self.pending.lock().close("shim reader exited");
    }
}

#[cfg(unix)]
type PendingStdinMap = Arc<Mutex<PendingStdinAcks>>;

#[cfg(unix)]
struct ShimTransport {
    writer: tokio::sync::Mutex<akort_shim::client::ShimWriter>,
    stdin_lock: Arc<tokio::sync::Mutex<()>>,
    pending_stdin: PendingStdinMap,
    gate: watch::Sender<ReaderGate>,
    exited: watch::Sender<Option<ShimExit>>,
    child: Option<tokio::sync::Mutex<Child>>,
}

#[cfg(unix)]
impl ShimTransport {
    fn arm(&self) {
        self.gate.send_if_modified(|state| {
            if *state == ReaderGate::Parked {
                *state = ReaderGate::Armed;
                true
            } else {
                false
            }
        });
    }

    fn shutdown_if_parked(&self) -> bool {
        let mut was_parked = false;
        self.gate.send_if_modified(|state| {
            if *state == ReaderGate::Parked {
                *state = ReaderGate::Shutdown;
                was_parked = true;
                true
            } else {
                false
            }
        });
        was_parked
    }

    async fn send_frame(
        &self,
        frame: &akort_shim::ClientFrame,
    ) -> Result<(), akort_shim::ShimError> {
        self.writer.lock().await.send(frame).await
    }

    async fn send_stdin(&self, tag: String, bytes: Vec<u8>) -> Result<bool, Unsent> {
        let unproven = |reason: String| Unsent {
            unwritten: false,
            reason,
        };
        let rx = {
            let mut pending = self.pending_stdin.lock();
            if pending.closed {
                let reason = pending
                    .close_reason
                    .as_deref()
                    .unwrap_or("shim reader closed");
                return Err(Unsent {
                    unwritten: true,
                    reason: format!("shim session closed: {reason}"),
                });
            }
            let (tx, rx) = oneshot::channel();
            pending.waiters.insert(tag.clone(), tx);
            rx
        };
        if let Err(error) = self
            .send_frame(&akort_shim::ClientFrame::Stdin {
                tag: tag.clone(),
                bytes,
            })
            .await
        {
            self.pending_stdin.lock().waiters.remove(&tag);
            return Err(unproven(format!("shim stdin send: {error}")));
        }
        match rx.await {
            Ok(Ok(duplicate)) => Ok(duplicate),
            Ok(Err(reason)) => Err(Unsent {
                unwritten: reason == akort_shim::STDIN_CLOSED,
                reason,
            }),
            Err(_) => Err(unproven("shim reader closed awaiting stdin ack".into())),
        }
    }
}

impl Session {
    fn abort_io_tasks(&self) {
        #[cfg(unix)]
        if let SessionTransport::Shim(shim) = &self.transport {
            let _ = shim.gate.send(ReaderGate::Shutdown);
        }
        for task in self.io_tasks.lock().drain(..) {
            task.abort();
        }
    }

    fn note_stderr(&self, line: &str) {
        if is_launcher_complaint(line) {
            self.last_words.send_modify(|words| words.complaint = true);
        }
    }

    /// Queues `attempt` and marks it unproven until its write is acknowledged or known never to have begun.
    fn enqueue(&self, attempt: &TurnAttempt) -> Enqueued {
        let mut book = self.book.lock();
        if let Some(accepted) = book.delivered.get(&attempt.intent_key) {
            return Enqueued::Delivered(accepted.clone());
        }
        if book.unproven.contains(&attempt.intent_key) {
            return Enqueued::Unproven;
        }
        if book.closed.is_some() {
            return Enqueued::Closed;
        }
        book.unproven.insert(attempt.intent_key.clone());
        book.queue.push_back(Queued {
            attempt: attempt.clone(),
            cancel_requested: false,
            evidence: Evidence::default(),
            reported_models: Vec::new(),
        });
        Enqueued::Queued
    }

    fn unqueue(&self, attempt: &TurnAttempt) {
        self.book
            .lock()
            .queue
            .retain(|queued| queued.attempt.intent_key != attempt.intent_key);
    }

    fn delivered(&self, attempt: &TurnAttempt) -> TurnAccepted {
        let accepted = TurnAccepted {
            runtime_ack_id: runtime_ack_id(&self.external_session_id, &attempt.intent_key),
        };
        let mut book = self.book.lock();
        book.unproven.remove(&attempt.intent_key);
        book.delivered
            .insert(attempt.intent_key.clone(), accepted.clone());
        accepted
    }

    /// Proof that the sandbox never started claude: its shell complained, claude wrote nothing, and the exit code is the
    /// shell's own for a failed exec.
    async fn not_started(&self) -> Option<NotRun> {
        let mut words = self.last_words.subscribe();
        let ended = words.wait_for(|words| words.stdout_ended && words.stderr_ended);
        let silent = match tokio::time::timeout(LAST_WORDS_TIMEOUT, ended).await {
            Ok(Ok(words)) => words.complaint && !words.spoke,
            _ => false,
        };
        if !silent {
            return None;
        }
        let exit_code = match &self.transport {
            SessionTransport::Direct { child, .. } => {
                let exited = async { child.lock().await.wait().await };
                tokio::time::timeout(LAST_WORDS_TIMEOUT, exited)
                    .await
                    .ok()?
                    .ok()?
                    .code()?
            }
            #[cfg(unix)]
            SessionTransport::Shim(shim) => match &*shim.exited.borrow() {
                Some(ShimExit::Exited { code, .. }) => (*code)?,
                _ => return None,
            },
        };
        is_exec_failure(exit_code).then(|| NotRun::Program {
            adapter: "claude",
            program: self.program.clone(),
            exit_code,
        })
    }

    /// A turn of which nothing was written.
    async fn unwritten(&self, attempt: &TurnAttempt) -> PoolError {
        self.unqueue(attempt);
        self.book.lock().unproven.remove(&attempt.intent_key);
        PoolError::NeverRan(
            self.not_started()
                .await
                .unwrap_or(NotRun::SessionOver("claude")),
        )
    }

    /// A turn claude may have read: only proof that claude never started says otherwise.
    async fn unacknowledged(&self, attempt: &TurnAttempt, reason: &str) -> PoolError {
        self.unqueue(attempt);
        match self.not_started().await {
            Some(why) => {
                self.book.lock().unproven.remove(&attempt.intent_key);
                PoolError::NeverRan(why)
            }
            None => PoolError::Launch(format!("claude: write not acknowledged: {reason}")),
        }
    }

    /// Ends every open turn: claude is gone, or was never there.
    async fn close(&self, reason: String, observer: Option<&dyn TurnObserver>) {
        let failed = match self.not_started().await {
            Some(why) => TurnOutcome::NotRun(why),
            None => TurnOutcome::Failed(reason.clone()),
        };
        let unsettled: Vec<_> = {
            let mut book = self.book.lock();
            book.closed = Some(reason);
            book.queue.drain(..).collect()
        };
        let Some(observer) = observer else {
            return;
        };
        for queued in unsettled {
            let outcome = match queued.cancel_requested {
                true => TurnOutcome::Cancelled,
                false => failed.clone(),
            };
            observer
                .on_turn_settled(&self.agent_id, &queued.attempt, outcome)
                .await;
        }
    }
}

enum Enqueued {
    Queued,
    Delivered(TurnAccepted),
    /// An earlier write of the same turn was never acknowledged.
    Unproven,
    Closed,
}

/// A stdin frame that was not acknowledged.
#[cfg(unix)]
#[derive(Debug)]
struct Unsent {
    /// Whether the shim provably wrote none of it.
    unwritten: bool,
    reason: String,
}

#[derive(Default)]
struct TurnBook {
    delivered: BTreeMap<String, TurnAccepted>,
    /// Intents whose write began and was never acknowledged; claude may have read them.
    unproven: BTreeSet<String>,
    /// Turns written to stdin and not yet settled; claude answers them in order.
    queue: VecDeque<Queued>,
    closed: Option<String>,
    cumulative_input_tokens: u64,
    /// Prompt size of the latest main-loop request; the turn's `result` usage sums every request, so it is not the live context.
    context_tokens: u64,
}

struct Queued {
    attempt: TurnAttempt,
    cancel_requested: bool,
    /// Provider failure evidence seen while this attempt ran.
    evidence: Evidence,
    /// Distinct provider-reported models observed during this attempt.
    reported_models: Vec<String>,
}

/// Structured outage evidence of one attempt; any later healthy event of the attempt clears it.
#[derive(Debug, Default)]
struct Evidence {
    retry_status: Option<u16>,
    retry_delay_ms: Option<u64>,
    /// The SDK's assistant error code (`rate_limit`, `server_error`, ...).
    error_code: Option<String>,
    rejected_limit: Option<RejectedLimit>,
}

#[derive(Debug)]
struct RejectedLimit {
    resets_at: Option<DateTime<Utc>>,
    window: Option<QuotaWindowKind>,
}

impl ClaudeCli {
    pub fn new(host: Arc<dyn ProcessHost>, config: ClaudeConfig) -> Self {
        Self {
            host,
            config,
            observer: None,
            sessions: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.observer.as_ref()
    }

    /// How the live session behind `launch` was contained, if this adapter owns it.
    pub fn containment_mode(&self, launch: &SessionLaunch) -> Option<ContainmentMode> {
        self.sessions
            .lock()
            .get(&launch.session_bind_token)
            .and_then(|session| session.mode)
    }

    #[cfg(unix)]
    fn shim_config(&self) -> Option<(&Path, &Path)> {
        Some((
            self.config.shim_binary.as_deref()?,
            self.config.state_dir.as_deref()?,
        ))
    }

    fn session(&self, launch: &SessionLaunch) -> Result<Arc<Session>, PoolError> {
        self.sessions
            .lock()
            .get(&launch.session_bind_token)
            .cloned()
            .ok_or_else(|| {
                PoolError::TurnRejected(format!(
                    "claude: no live session for {}",
                    launch.external_session_id
                ))
            })
    }

    async fn launch(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
        resume: Option<&str>,
    ) -> Result<SessionLaunch, PoolError> {
        let config = &self.config;
        let state_dir = config.state_dir.as_deref().ok_or_else(|| {
            PoolError::LaunchRefused("claude: no daemon state_dir configured".into())
        })?;
        let bridge = config.mcp_bridge.as_ref().ok_or_else(|| {
            PoolError::LaunchRefused(
                "claude: no MCP bridge configured; refusing an MCP-less session".into(),
            )
        })?;
        let egress_bridge = match (config.egress_proxy, config.bridge_path.as_ref()) {
            (true, None) => {
                return Err(PoolError::LaunchRefused(
                    "claude: egress proxy requires a bridge_path; refusing a launch without egress control"
                        .into(),
                ));
            }
            (true, Some(path)) => Some(path),
            (false, _) => None,
        };
        let sock_dir = agent_socket_dir(state_dir, &key.agent_id).map_err(launch_error)?;
        let mcp_sock = sock_dir.join(MCP_SOCKET_FILE);
        let extra_user_homes: Vec<&Path> = spec
            .env
            .get("HOME")
            .map(|home| Path::new(home.as_str()))
            .into_iter()
            .collect();
        let explicit_home = spec
            .env
            .get(ENV_CLAUDE_CONFIG_DIR)
            .map(|dir| Path::new(dir.as_str()));
        let claude_home =
            match akort_daemon_routing::routing::accounts::resolve_and_verify_launch_home(
                state_dir,
                "claude",
                &key.account_key,
                explicit_home,
                &extra_user_homes,
            )
            .map_err(|reason| PoolError::LaunchRefused(format!("claude: {reason}")))?
            {
                Some(resolved) => resolved,
                None => {
                    // claude keeps its session store under CLAUDE_CONFIG_DIR; it must outlive the process for `--resume`.
                    let home =
                        ensure_agent_home_dir(state_dir, &key.agent_id).map_err(launch_error)?;
                    akort_daemon_routing::routing::accounts::verify_isolated_cli_home(
                        &home,
                        &extra_user_homes,
                    )
                    .map_err(|reason| PoolError::LaunchRefused(format!("claude: {reason}")))?;
                    home
                }
            };
        let external_session_id =
            resume.map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned);
        let args = launch_args(
            config,
            bridge,
            &mcp_sock,
            spec,
            resume,
            &external_session_id,
        );

        let sandbox = build_sandbox_spec(
            config,
            key,
            spec,
            &sock_dir,
            &mcp_sock,
            &claude_home,
            egress_bridge.map(PathBuf::as_path),
        );

        refuse_hidden_program("claude", &config.containment, &sandbox, &config.binary)?;

        #[cfg(unix)]
        if let Some(shim_binary) = config.shim_binary.as_deref() {
            return self
                .launch_via_shim(
                    key,
                    binding,
                    resume.is_some(),
                    state_dir,
                    shim_binary,
                    external_session_id,
                    sandbox,
                    &args,
                )
                .await;
        }

        let io = SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
        };
        let contained = launch_contained(&config.containment, &sandbox, &config.binary, &args, io)
            .map_err(launch_error)?;
        let mut child = contained.child;
        let identity = child
            .id()
            .and_then(|pid| ProcfsHost::start_identity(pid).map(|identity| (pid, identity)));
        let Some((pid, start_identity)) = identity else {
            let _ = child.start_kill();
            return Err(PoolError::Launch(
                "claude: launched process has no verifiable identity".into(),
            ));
        };
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.start_kill();
            return Err(PoolError::Launch("claude: stdio pipes missing".into()));
        };

        let launch = SessionLaunch {
            pid: Some(pid),
            start_identity: Some(start_identity),
            external_session_id: external_session_id.clone(),
            control_channel_uri: None,
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: own_process_group(pid),
        };
        let session = Arc::new(Session {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(binding.session_gen),
            model: Mutex::new(String::new()),
            external_session_id,
            program: config.binary.clone(),
            transport: SessionTransport::Direct {
                stdin: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
                child: Box::new(tokio::sync::Mutex::new(child)),
            },
            book: Mutex::new(TurnBook::default()),
            io_tasks: Mutex::new(Vec::new()),
            mode: Some(contained.mode),
            last_words: watch::Sender::default(),
        });
        let reader = tokio::spawn(read_stream(session.clone(), stdout, self.observer.clone()));
        let drain = tokio::spawn(drain_stderr(session.clone(), stderr));
        session.io_tasks.lock().extend([reader, drain]);
        tracing::info!(
            agent_id = %key.agent_id,
            session = %launch.external_session_id,
            resumed = resume.is_some(),
            mode = ?contained.mode,
            "claude session launched"
        );
        self.sessions
            .lock()
            .insert(launch.session_bind_token.clone(), session);
        Ok(launch)
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    async fn launch_via_shim(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        resumed: bool,
        state_dir: &Path,
        shim_binary: &Path,
        external_session_id: String,
        sandbox: WorkerSandboxSpec,
        args: &[String],
    ) -> Result<SessionLaunch, PoolError> {
        let shims_dir = ensure_shims_dir(state_dir, "claude")?;
        let (shim_id, control_channel_uri) = match binding.control_channel_uri.as_deref() {
            Some(uri) => (
                akort_shim::parse_shim_uri(uri)
                    .map_err(|err| PoolError::LaunchRefused(format!("claude: {err}")))?,
                Some(uri.to_owned()),
            ),
            None => {
                let id = akort_shim::ShimId::new();
                let uri = akort_shim::shim_uri(&id);
                (id, Some(uri))
            }
        };
        let socket = akort_shim::socket_path(state_dir, &shim_id)
            .map_err(|err| PoolError::LaunchRefused(format!("claude: {err}")))?;
        let stderr_log = shims_dir.join(format!("{}.log", shim_id.as_str()));
        let resolved_shim = resolve_shim_binary(shim_binary, "claude")?;
        let shim_cmd = akort_shim::ShimCommand {
            binary: resolved_shim,
            socket: socket.clone(),
            bind_token: binding.session_bind_token.clone(),
            label: external_session_id.clone(),
            stdio: akort_shim::StdioMode::Pipe,
            orphan_timeout: Some(akort_shim::DEFAULT_ORPHAN_TIMEOUT),
            ring_bytes: akort_shim::DEFAULT_RING_BYTES,
            stderr_log: Some(stderr_log.clone()),
        };
        let sandbox = sandbox.with_supervisor(shim_cmd.argv());
        let io = SpawnIo {
            stdin: Stdio::null(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        let mut contained = spawn_contained(
            &self.config.containment,
            &sandbox,
            &self.config.binary,
            args,
            io,
        )
        .map_err(launch_error)?
        .ready_async()
        .await
        .map_err(launch_error)?;
        let identity = contained
            .child
            .id()
            .and_then(|pid| ProcfsHost::start_identity(pid).map(|identity| (pid, identity)));
        let Some((pid, start_identity)) = identity else {
            contained.kill_process_group();
            let _ = contained.child.wait().await;
            return Err(PoolError::Launch(
                "claude: launched shim has no verifiable identity".into(),
            ));
        };

        let (client, welcome) = match connect_shim_with_retry(
            &socket,
            &binding.session_bind_token,
            &mut contained.child,
        )
        .await
        {
            Ok(connected) => connected,
            Err(error) => {
                contained.kill_process_group();
                let exited = contained.child.wait().await.is_ok();
                return Err(match (exited, error) {
                    (false, _) => PoolError::MayStillRun(Some(StrayProcess {
                        pid,
                        start_identity,
                    })),
                    (true, PoolError::Launch(_)) => PoolError::NeverRan(NotRun::ExitedUnready {
                        adapter: "claude",
                        log: stderr_log,
                    }),
                    (true, error) => error,
                });
            }
        };
        let welcome_valid = welcome.version == akort_shim::PROTOCOL_VERSION
            && welcome.mode == akort_shim::StdioMode::Pipe
            && welcome.shim_pid == pid
            && akort_shim::ct_eq_token(&welcome.bind_token, &binding.session_bind_token)
            && welcome.label == external_session_id;
        if !welcome_valid {
            drop(client);
            contained.kill_process_group();
            let _ = contained.child.wait().await;
            return Err(PoolError::BindingMismatch(
                "claude: shim Welcome pid, token, or label mismatch".into(),
            ));
        }

        let launch = SessionLaunch {
            pid: Some(pid),
            start_identity: Some(start_identity),
            external_session_id: external_session_id.clone(),
            control_channel_uri,
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: own_process_group(pid),
        };
        let session = build_shim_session(
            key,
            binding.session_gen,
            external_session_id,
            self.config.binary.clone(),
            client,
            Some(contained.child),
            Some(contained.mode),
            ReaderGate::Armed,
            BTreeMap::new(),
            self.observer.clone(),
        );
        tracing::info!(
            agent_id = %key.agent_id,
            session = %launch.external_session_id,
            shim_pid = pid,
            resumed,
            mode = ?contained.mode,
            "claude session launched via shim"
        );
        self.sessions
            .lock()
            .insert(launch.session_bind_token.clone(), session);
        Ok(launch)
    }

    async fn stop(
        &self,
        session: Arc<Session>,
        launch: &SessionLaunch,
    ) -> Result<TerminateOutcome, PoolError> {
        match &session.transport {
            SessionTransport::Direct { stdin, child } => {
                stdin.lock().await.take();
                let mut child = child.lock().await;
                let outcome = match tokio::time::timeout(self.config.eof_grace, child.wait()).await
                {
                    Ok(Ok(_)) => TerminateOutcome::NotRunning,
                    Ok(Err(error)) => {
                        return Err(PoolError::Signal(format!("claude: wait: {error}")));
                    }
                    Err(_) => {
                        let signalled = terminate_verified(self.host.as_ref(), launch)?;
                        if tokio::time::timeout(self.config.term_grace, child.wait())
                            .await
                            .is_err()
                        {
                            // The handle is unreaped, so its pid cannot have been reused.
                            tracing::warn!(session = %session.external_session_id, "claude ignored SIGTERM; killing");
                            child.kill().await.map_err(|error| {
                                PoolError::Signal(format!("claude: kill: {error}"))
                            })?;
                        }
                        signalled
                    }
                };
                drop(child);
                drain_io_tasks(&session, self.config.term_grace).await;
                Ok(outcome)
            }
            #[cfg(unix)]
            SessionTransport::Shim(shim) => self.stop_shim(&session, shim, launch).await,
        }
    }

    #[cfg(unix)]
    async fn stop_shim(
        &self,
        session: &Arc<Session>,
        shim: &Arc<ShimTransport>,
        launch: &SessionLaunch,
    ) -> Result<TerminateOutcome, PoolError> {
        let was_parked = shim.shutdown_if_parked();
        let mut exited_rx = shim.exited.subscribe();
        let mut broken = false;

        if shim
            .send_frame(&akort_shim::ClientFrame::CloseStdin)
            .await
            .is_err()
        {
            broken = true;
        }
        let mut observed_exit = if !broken {
            wait_shim_exit(&mut exited_rx, self.config.eof_grace).await
        } else {
            None
        };
        if !broken && observed_exit.is_none() {
            if shim
                .send_frame(&akort_shim::ClientFrame::Signal {
                    kind: akort_shim::SignalKind::Term,
                })
                .await
                .is_err()
            {
                broken = true;
            } else {
                observed_exit = wait_shim_exit(&mut exited_rx, self.config.term_grace).await;
            }
        }
        if !broken && observed_exit.is_none() {
            if shim
                .send_frame(&akort_shim::ClientFrame::AdminShutdown)
                .await
                .is_err()
            {
                broken = true;
            } else {
                observed_exit = wait_shim_exit(&mut exited_rx, self.config.term_grace).await;
            }
        }

        if let Some(ShimExit::Exited { seq, .. }) = observed_exit {
            // Unparked consumer tasks flush durably and send Ack; parked ones exited without acking.
            if was_parked {
                let _ = shim.send_frame(&akort_shim::ClientFrame::Ack { seq }).await;
            } else {
                drain_io_tasks(session, self.config.term_grace).await;
                let _ = shim.send_frame(&akort_shim::ClientFrame::Ack { seq }).await;
            }
        } else {
            if matches!(observed_exit, Some(ShimExit::Disconnected)) {
                broken = true;
            }
            session.abort_io_tasks();
        }

        let shim_exited = self.await_shim_process_exit(shim, launch).await;
        if !shim_exited && !broken {
            let _ = shim
                .send_frame(&akort_shim::ClientFrame::AdminShutdown)
                .await;
            if self.await_shim_process_exit(shim, launch).await {
                drain_io_tasks(session, self.config.term_grace).await;
                return Ok(TerminateOutcome::NotRunning);
            }
            broken = true;
        }
        if !shim_exited && broken {
            let fallback = terminate_verified(self.host.as_ref(), launch)?;
            if fallback == TerminateOutcome::NotRunning
                || self.await_shim_process_exit(shim, launch).await
            {
                drain_io_tasks(session, self.config.term_grace).await;
                return Ok(TerminateOutcome::NotRunning);
            }
            if let Some(child_mutex) = &shim.child {
                let mut child = child_mutex.lock().await;
                let _ = child.kill().await;
                let _ = child.wait().await;
                drain_io_tasks(session, self.config.term_grace).await;
                return Ok(TerminateOutcome::NotRunning);
            }
            drain_io_tasks(session, self.config.term_grace).await;
            return Ok(fallback);
        }
        drain_io_tasks(session, self.config.term_grace).await;
        Ok(TerminateOutcome::NotRunning)
    }

    #[cfg(unix)]
    async fn await_shim_process_exit(&self, shim: &ShimTransport, launch: &SessionLaunch) -> bool {
        if let Some(child_mutex) = &shim.child {
            let mut child = child_mutex.lock().await;
            return matches!(
                tokio::time::timeout(self.config.term_grace, child.wait()).await,
                Ok(Ok(_))
            );
        }
        if let (Some(pid), Some(start_identity)) = (launch.pid, launch.start_identity.as_ref()) {
            let proof = HostProof {
                host: self.host.clone(),
                pid,
                start_identity: start_identity.clone(),
                grace: self.config.term_grace,
            };
            return proof.exited().await;
        }
        false
    }
}

impl Observed for ClaudeCli {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        ClaudeCli::with_observer(self, observer)
    }
}

/// The provider path an account without its own route endpoint is probed on.
pub const CLAUDE_API_BASE: &str = "https://api.anthropic.com";

impl RuntimeAdapter for ClaudeCli {
    fn adapter_key(&self) -> &'static str {
        "claude"
    }

    fn probe<'a>(
        &'a self,
        target: &'a akort_providers::pool::ProbeTarget,
    ) -> Io<'a, akort_providers::pool::ProbeOutcome> {
        Box::pin(akort_providers::probe::probe_fixed_base(
            target,
            CLAUDE_API_BASE,
        ))
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::PerSessionSubprocess
    }

    /// Contained only while bubblewrap works now; `launch_contained` refuses a scope join it cannot honour.
    fn launch_contract(&self) -> akort_providers::pool::LaunchContract {
        match akort_daemon_containment::containment::probe_containment_available(
            &self.config.containment,
        ) {
            Ok(_) => akort_providers::pool::LaunchContract::Contained,
            Err(_) => akort_providers::pool::LaunchContract::Uncovered,
        }
    }

    fn reconnectable(&self) -> bool {
        #[cfg(unix)]
        {
            self.shim_config().is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn prepare<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some((_, state_dir)) = self.shim_config() {
                ensure_shims_dir(state_dir, "claude")?;
                let shim_id = akort_shim::ShimId::new();
                akort_shim::socket_path(state_dir, &shim_id)
                    .map_err(|err| PoolError::LaunchRefused(format!("claude: {err}")))?;
                return Ok(Prepared {
                    control_channel_uri: Some(akort_shim::shim_uri(&shim_id)),
                });
            }
            Ok(Prepared::default())
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move { self.launch(key, spec, binding, None).await })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.launch(key, spec, binding, Some(external_session_id))
                .await
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            #[cfg(not(unix))]
            {
                let _ = (key, binding);
                Err(ReattachRefused::NotReconnectable)
            }
            #[cfg(unix)]
            {
                let Some((_, state_dir)) = self.shim_config() else {
                    return Err(ReattachRefused::NotReconnectable);
                };
                let Some(uri) = binding.control_channel_uri.as_deref() else {
                    return Err(ReattachRefused::Mismatch);
                };
                let Ok(shim_id) = akort_shim::parse_shim_uri(uri) else {
                    return Err(ReattachRefused::Mismatch);
                };
                let Ok(socket) = akort_shim::socket_path(state_dir, &shim_id) else {
                    return Err(ReattachRefused::Mismatch);
                };
                let (client, welcome) = match tokio::time::timeout(
                    SHIM_CONNECT_TIMEOUT,
                    akort_shim::client::ShimClient::connect(&socket, &binding.session_bind_token),
                )
                .await
                {
                    Ok(Ok(connected)) => connected,
                    Ok(Err(akort_shim::ShimError::Io(io)))
                        if io.kind() == std::io::ErrorKind::NotFound =>
                    {
                        return Err(ReattachRefused::Absent);
                    }
                    Ok(Err(_)) | Err(_) => return Err(ReattachRefused::Mismatch),
                };
                if welcome.version != akort_shim::PROTOCOL_VERSION
                    || welcome.mode != akort_shim::StdioMode::Pipe
                    || !akort_shim::ct_eq_token(&welcome.bind_token, &binding.session_bind_token)
                    || welcome.label.is_empty()
                {
                    return Err(ReattachRefused::Mismatch);
                }
                let external_session_id = welcome.label;
                let mut delivered = BTreeMap::new();
                for tag in welcome.stdin_tags {
                    if !tag.starts_with(SHIM_INTERRUPT_TAG_PREFIX) {
                        delivered.insert(
                            tag.clone(),
                            TurnAccepted {
                                runtime_ack_id: runtime_ack_id(&external_session_id, &tag),
                            },
                        );
                    }
                }
                let launch = SessionLaunch {
                    pid: Some(welcome.shim_pid),
                    start_identity: ProcfsHost::start_identity(welcome.shim_pid),
                    external_session_id: external_session_id.clone(),
                    control_channel_uri: binding.control_channel_uri.clone(),
                    session_bind_token: binding.session_bind_token.clone(),
                    process_group_token: own_process_group(welcome.shim_pid),
                };
                let session = build_shim_session(
                    key,
                    binding.session_gen,
                    external_session_id,
                    self.config.binary.clone(),
                    client,
                    None,
                    None,
                    ReaderGate::Parked,
                    delivered,
                    self.observer.clone(),
                );
                if let Some(previous) = self
                    .sessions
                    .lock()
                    .insert(binding.session_bind_token.clone(), session)
                {
                    previous.abort_io_tasks();
                }
                tracing::info!(
                    agent_id = %key.agent_id,
                    session = %launch.external_session_id,
                    shim_pid = welcome.shim_pid,
                    "claude session reattached via shim"
                );
                Ok(Reattached {
                    launch,
                    session_gen: binding.session_gen,
                })
            }
        })
    }

    /// Stdin EOF, then a verified SIGTERM after `eof_grace`; a launch this adapter does not own is only signalled.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let owned = self.sessions.lock().remove(&launch.session_bind_token);
            match owned {
                Some(session) => self.stop(session, launch).await,
                None => terminate_verified(self.host.as_ref(), launch),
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
            let line = user_message(turn);
            let attempt = turn.attempt.clone();
            // Detached so a dropped caller cannot leave a half-written line or an unrecorded delivery.
            tokio::spawn(async move {
                match &session.transport {
                    SessionTransport::Direct { stdin, .. } => {
                        let mut stdin = stdin.clone().lock_owned().await;
                        match session.enqueue(&attempt) {
                            Enqueued::Queued => {}
                            Enqueued::Delivered(accepted) => return Ok(accepted),
                            Enqueued::Unproven => {
                                return Err(session
                                    .unacknowledged(&attempt, "already written once")
                                    .await);
                            }
                            Enqueued::Closed => return Err(session.unwritten(&attempt).await),
                        }
                        let mut taken = 0;
                        let written = match stdin.as_mut() {
                            Some(pipe) => write_counted(pipe, &line, &mut taken).await,
                            None => Err(std::io::ErrorKind::BrokenPipe.into()),
                        };
                        match written {
                            Ok(()) => Ok(session.delivered(&attempt)),
                            Err(_) if taken == 0 => Err(session.unwritten(&attempt).await),
                            Err(error) => Err(session
                                .unacknowledged(&attempt, &format!("stdin write: {error}"))
                                .await),
                        }
                    }
                    #[cfg(unix)]
                    SessionTransport::Shim(shim) => {
                        shim.arm();
                        let _stdin_guard = shim.stdin_lock.clone().lock_owned().await;
                        match session.enqueue(&attempt) {
                            Enqueued::Queued => {}
                            Enqueued::Delivered(accepted) => return Ok(accepted),
                            Enqueued::Unproven => {
                                return Err(session
                                    .unacknowledged(&attempt, "already written once")
                                    .await);
                            }
                            Enqueued::Closed => return Err(session.unwritten(&attempt).await),
                        }
                        let sent = shim.send_stdin(attempt.intent_key.clone(), line).await;
                        match sent {
                            Ok(_duplicate) => Ok(session.delivered(&attempt)),
                            Err(unsent) if unsent.unwritten => {
                                Err(session.unwritten(&attempt).await)
                            }
                            // The exit may be reported before the ack of a write claude already read.
                            Err(unsent) => {
                                Err(session.unacknowledged(&attempt, &unsent.reason).await)
                            }
                        }
                    }
                }
            })
            .await
            .map_err(|error| PoolError::Launch(format!("claude: delivery task: {error}")))?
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
                    "claude session {} is not live in this daemon",
                    launch.external_session_id
                ));
            };
            let started = async { session.not_started().await.is_none() };
            {
                let book = session.book.lock();
                if let Some(accepted) = book.delivered.get(intent_key) {
                    return TurnReconcile::Accepted(accepted.clone());
                }
                if !book.unproven.contains(intent_key) {
                    return TurnReconcile::NotExecuted;
                }
            }
            match started.await {
                true => TurnReconcile::Unknown(
                    "claude may have read the message: its write was never acknowledged".into(),
                ),
                false => TurnReconcile::NotExecuted,
            }
        })
    }

    /// Sends a stream-json `interrupt` once the turn is the one claude is running; it settles `Cancelled`.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let running = {
                let mut book = session.book.lock();
                let Some(index) = book
                    .queue
                    .iter()
                    .position(|queued| queued.attempt == *attempt)
                else {
                    return Ok(());
                };
                book.queue[index].cancel_requested = true;
                index == 0
            };
            if running {
                send_interrupt(&session).await?;
            }
            Ok(())
        })
    }

    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        _provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            #[cfg(not(unix))]
            let _ = attempt;
            let session = self.session(launch)?;
            match &session.transport {
                SessionTransport::Direct { .. } => Err(PoolError::Unsupported("resume_tracking")),
                #[cfg(unix)]
                SessionTransport::Shim(shim) => {
                    {
                        let mut book = session.book.lock();
                        if !book.delivered.contains_key(&attempt.intent_key) {
                            return Err(PoolError::TurnRejected(format!(
                                "claude: attempt {} was not delivered to session {}",
                                attempt.intent_key, session.external_session_id
                            )));
                        }
                        if let Some(reason) = &book.closed {
                            return Err(PoolError::Launch(format!(
                                "claude: session closed: {reason}"
                            )));
                        }
                        if !book
                            .queue
                            .iter()
                            .any(|queued| queued.attempt.intent_key == attempt.intent_key)
                        {
                            book.queue.push_front(Queued {
                                attempt: attempt.clone(),
                                cancel_requested: false,
                                evidence: Evidence::default(),
                                reported_models: Vec::new(),
                            });
                        }
                    }
                    shim.arm();
                    Ok(())
                }
            }
        })
    }
}

fn build_sandbox_spec(
    config: &ClaudeConfig,
    key: &SessionKey,
    spec: &LaunchSpec,
    sock_dir: &Path,
    mcp_sock: &Path,
    claude_home: &Path,
    egress_bridge: Option<&Path>,
) -> WorkerSandboxSpec {
    let mut sandbox = WorkerSandboxSpec::new(&key.agent_id, &spec.cwd, sock_dir)
        .with_mcp_sock_path(mcp_sock)
        .with_allow_uncontained_local_workers(config.containment.allow_uncontained_local_workers);
    if let Some(bridge) = egress_bridge {
        sandbox = sandbox
            .with_network_mode(NetworkMode::EgressProxy {
                egress_sock_path: sock_dir.join(EGRESS_SOCKET_FILE),
            })
            .with_egress_forwarder(bridge);
    }
    for (name, value) in &spec.env {
        sandbox = match name.as_str() {
            ENV_AGENT_TOKEN => sandbox.with_agent_bearer_token(value.clone()),
            ENV_CLAUDE_CONFIG_DIR => sandbox,
            ENV_FOLDERS_MANIFEST => sandbox
                .with_ro_state_file(value.clone())
                .with_extra_env(name.clone(), value.clone()),
            _ => sandbox.with_extra_env(name.clone(), value.clone()),
        };
    }
    sandbox
        .with_cli_program(&config.binary)
        .with_scope_join(spec.scope_join.clone())
        .with_rw_path(claude_home)
        .with_extra_env(ENV_CLAUDE_CONFIG_DIR, claude_home.to_string_lossy())
}

fn launch_error(error: ContainmentError) -> PoolError {
    contained_launch_error("claude", error)
}

fn launch_args(
    config: &ClaudeConfig,
    bridge: &McpBridge,
    mcp_sock: &std::path::Path,
    spec: &LaunchSpec,
    resume: Option<&str>,
    external_session_id: &str,
) -> Vec<String> {
    let mut bridge_args = bridge.args.clone();
    bridge_args.push(mcp_sock.to_string_lossy().into_owned());
    let mcp_config = json!({
        "mcpServers": {
            "akort": { "type": "stdio", "command": bridge.command, "args": bridge_args }
        }
    });
    let mut args: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--strict-mcp-config",
        "--mcp-config",
    ]
    .map(str::to_owned)
    .into();
    args.push(mcp_config.to_string());
    args.extend([
        "--disallowedTools".to_owned(),
        claude_disallowed_tools_arg(spec.role()),
    ]);
    if let Some(model) = &spec.model {
        args.extend(["--model".to_owned(), model.clone()]);
    }
    // A pre-assigned id makes the session id known at spawn; the init event must then confirm it.
    let session_flag = if resume.is_some() {
        "--resume"
    } else {
        "--session-id"
    };
    args.extend([session_flag.to_owned(), external_session_id.to_owned()]);
    args.extend(config.extra_args.iter().cloned());
    args
}

/// `pgid:<pid>` only when the leader owns its process group; a shared group is never recorded.
#[cfg(unix)]
fn own_process_group(pid: u32) -> Option<String> {
    let typed = rustix::process::Pid::from_raw(i32::try_from(pid).ok()?)?;
    let pgid = rustix::process::getpgid(Some(typed)).ok()?;
    (pgid == typed).then(|| akort_providers::pool::process_group_token(pid))
}

#[cfg(not(unix))]
fn own_process_group(_pid: u32) -> Option<String> {
    None
}

/// The stream-json user message; a replacement session's first turn carries its handoff replay ahead of `text`.
fn user_message(turn: &TurnRequest) -> Vec<u8> {
    let mut content = Vec::new();
    if let Some(replay) = &turn.replay {
        content.push(json!({ "type": "text", "text": render_replay(replay) }));
    }
    content.push(json!({ "type": "text", "text": turn.text }));
    let mut line = json!({
        "type": "user",
        "message": { "role": "user", "content": content },
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');
    line
}

fn runtime_ack_id(session_id: &str, intent_key: &str) -> String {
    format!("claude:{session_id}:{intent_key}")
}

#[cfg(unix)]
async fn connect_shim_with_retry(
    socket: &Path,
    bind_token: &str,
    child: &mut Child,
) -> Result<(akort_shim::client::ShimClient, akort_shim::WelcomeInfo), PoolError> {
    let deadline = tokio::time::Instant::now() + SHIM_CONNECT_TIMEOUT;
    let mut backoff = Duration::from_millis(10);
    loop {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return Err(PoolError::Launch(format!(
                "claude: shim socket {} handshake timed out",
                socket.display()
            )));
        };
        let connected = match tokio::time::timeout(
            remaining,
            akort_shim::client::ShimClient::connect(socket, bind_token),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                return Err(PoolError::Launch(format!(
                    "claude: shim socket {} handshake timed out",
                    socket.display()
                )));
            }
        };
        match connected {
            Ok(connected) => return Ok(connected),
            Err(akort_shim::ShimError::Io(io))
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return Err(PoolError::Launch(format!(
                            "claude: shim exited before socket ready ({status})"
                        )));
                    }
                    Err(err) => {
                        return Err(PoolError::Launch(format!("claude: shim try_wait: {err}")));
                    }
                    Ok(None) => {}
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(PoolError::Launch(format!(
                        "claude: shim socket {} not ready: {io}",
                        socket.display()
                    )));
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
            Err(err) => {
                return Err(PoolError::Launch(format!("claude: shim connect: {err}")));
            }
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn build_shim_session(
    key: &SessionKey,
    session_gen: i64,
    external_session_id: String,
    program: PathBuf,
    client: akort_shim::client::ShimClient,
    child: Option<Child>,
    mode: Option<ContainmentMode>,
    initial_gate: ReaderGate,
    delivered: BTreeMap<String, TurnAccepted>,
    observer: Option<Arc<dyn TurnObserver>>,
) -> Arc<Session> {
    let (reader, writer) = client.split();
    let pending_stdin: PendingStdinMap = Arc::new(Mutex::new(PendingStdinAcks::default()));
    let (gate_tx, gate_rx) = watch::channel(initial_gate);
    let (exited_tx, _exited_rx) = watch::channel(None);
    let (stream_tx, stream_rx) = mpsc::channel(SHIM_STREAM_CHANNEL_CAPACITY);
    let shim = Arc::new(ShimTransport {
        writer: tokio::sync::Mutex::new(writer),
        stdin_lock: Arc::new(tokio::sync::Mutex::new(())),
        pending_stdin: pending_stdin.clone(),
        gate: gate_tx,
        exited: exited_tx.clone(),
        child: child.map(tokio::sync::Mutex::new),
    });
    let session = Arc::new(Session {
        agent_id: key.agent_id.clone(),
        identity: key.sample_session(session_gen),
        model: Mutex::new(String::new()),
        external_session_id,
        program,
        transport: SessionTransport::Shim(shim.clone()),
        book: Mutex::new(TurnBook {
            delivered,
            ..TurnBook::default()
        }),
        io_tasks: Mutex::new(Vec::new()),
        mode,
        last_words: watch::Sender::default(),
    });
    // Dedicated reader task ensures `ShimReader::next` is never cancelled mid-frame by a `select!`.
    let pump = tokio::spawn(shim_frame_pump(reader, pending_stdin, exited_tx, stream_tx));
    let consumer = tokio::spawn(read_shim_stream(
        session.clone(),
        shim,
        gate_rx,
        stream_rx,
        observer,
    ));
    session.io_tasks.lock().extend([pump, consumer]);
    session
}

#[cfg(unix)]
async fn shim_frame_pump(
    mut reader: akort_shim::client::ShimReader,
    pending_stdin: PendingStdinMap,
    exited: watch::Sender<Option<ShimExit>>,
    stream_tx: mpsc::Sender<ShimStreamEvent>,
) {
    let _close_guard = PendingStdinCloseGuard {
        pending: pending_stdin.clone(),
    };
    loop {
        match reader.next().await {
            Ok(Some(akort_shim::ShimFrame::StdinAck { tag, duplicate })) => {
                if let Some(tx) = pending_stdin.lock().waiters.remove(&tag) {
                    let _ = tx.send(Ok(duplicate));
                }
            }
            Ok(Some(akort_shim::ShimFrame::StdinError { tag, reason })) => {
                if let Some(tx) = pending_stdin.lock().waiters.remove(&tag) {
                    let _ = tx.send(Err(reason));
                }
            }
            Ok(Some(akort_shim::ShimFrame::Out {
                seq,
                stream,
                more,
                bytes,
            })) => {
                // Keep draining even after a parked/shutdown consumer drops `stream_rx`.
                let _ = stream_tx
                    .send(ShimStreamEvent::Out {
                        seq,
                        stream,
                        more,
                        bytes,
                    })
                    .await;
            }
            Ok(Some(akort_shim::ShimFrame::Exited { seq, exit })) => {
                pending_stdin.lock().close("claude exited");
                exited.send_replace(Some(ShimExit::Exited {
                    seq,
                    code: exit.code,
                }));
                let _ = stream_tx.send(ShimStreamEvent::Exited { seq }).await;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                let reason = "claude shim disconnected".to_owned();
                pending_stdin.lock().close(&reason);
                exited.send_replace(Some(ShimExit::Disconnected));
                let _ = stream_tx.send(ShimStreamEvent::Disconnected(reason)).await;
                break;
            }
            Err(error) => {
                let reason = format!("claude shim read: {error}");
                pending_stdin.lock().close(&reason);
                exited.send_replace(Some(ShimExit::Disconnected));
                let _ = stream_tx.send(ShimStreamEvent::Disconnected(reason)).await;
                break;
            }
        }
    }
}

#[cfg(unix)]
async fn read_shim_stream(
    session: Arc<Session>,
    shim: Arc<ShimTransport>,
    mut gate_rx: watch::Receiver<ReaderGate>,
    mut stream_rx: mpsc::Receiver<ShimStreamEvent>,
    observer: Option<Arc<dyn TurnObserver>>,
) {
    match gate_rx.wait_for(|state| *state != ReaderGate::Parked).await {
        Ok(state) if *state == ReaderGate::Armed => {}
        _ => return,
    }
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut stdout_pending_start: Option<u64> = None;
    let mut stderr_pending_start: Option<u64> = None;
    let mut unflushed_stdout_start: Option<u64> = None;
    let mut max_completed_seq: u64 = 0;
    let mut last_acked_seq: u64 = 0;

    let (reason, exited_seq) = loop {
        match stream_rx.recv().await {
            Some(ShimStreamEvent::Out {
                seq,
                stream,
                more,
                bytes,
            }) => match stream {
                akort_shim::StreamKind::Stdout => {
                    if stdout_pending_start.is_none() {
                        stdout_pending_start = Some(seq);
                    }
                    session.last_words.send_modify(|words| words.spoke = true);
                    stdout_buf.extend_from_slice(&bytes);
                    if more {
                        continue;
                    }
                    let line_start_seq = stdout_pending_start.take().unwrap_or(seq);
                    max_completed_seq = max_completed_seq.max(seq);
                    let full = std::mem::take(&mut stdout_buf);
                    let raw = String::from_utf8_lossy(&full);
                    let line = raw.trim_end_matches(['\r', '\n']);
                    match serde_json::from_str::<Value>(line) {
                        Ok(event) => handle_event(&session, &event, observer.as_deref()).await,
                        Err(_) => {
                            tracing::debug!(
                                session = %session.external_session_id,
                                line = %redact_bearers(line),
                                "unparsed claude output"
                            );
                        }
                    }
                    let flushed = match &observer {
                        Some(observer) => observer.flush_durably().await,
                        None => true,
                    };
                    if flushed {
                        unflushed_stdout_start = None;
                    } else {
                        tracing::warn!(
                            session = %session.external_session_id,
                            seq,
                            "durable flush failed; withholding shim ack"
                        );
                        unflushed_stdout_start.get_or_insert(line_start_seq);
                        continue;
                    }
                    let safe_seq = safe_ack_seq(
                        max_completed_seq,
                        stdout_pending_start,
                        stderr_pending_start,
                        unflushed_stdout_start,
                    );
                    if safe_seq > last_acked_seq {
                        let _ = shim
                            .send_frame(&akort_shim::ClientFrame::Ack { seq: safe_seq })
                            .await;
                        last_acked_seq = safe_seq;
                    }
                }
                akort_shim::StreamKind::Stderr => {
                    if stderr_pending_start.is_none() {
                        stderr_pending_start = Some(seq);
                    }
                    stderr_buf.extend_from_slice(&bytes);
                    if more {
                        continue;
                    }
                    stderr_pending_start = None;
                    max_completed_seq = max_completed_seq.max(seq);
                    let full = std::mem::take(&mut stderr_buf);
                    let raw = String::from_utf8_lossy(&full);
                    let line = raw.trim_end_matches(['\r', '\n']);
                    tracing::debug!(
                        session = %session.external_session_id,
                        stderr = %redact_bearers(line),
                        "claude"
                    );
                    session.note_stderr(line);
                    let safe_seq = safe_ack_seq(
                        max_completed_seq,
                        stdout_pending_start,
                        stderr_pending_start,
                        unflushed_stdout_start,
                    );
                    if safe_seq > last_acked_seq {
                        let _ = shim
                            .send_frame(&akort_shim::ClientFrame::Ack { seq: safe_seq })
                            .await;
                        last_acked_seq = safe_seq;
                    }
                }
            },
            Some(ShimStreamEvent::Exited { seq }) => {
                break ("claude exited".to_owned(), Some(seq));
            }
            Some(ShimStreamEvent::Disconnected(reason)) => {
                break (reason, None);
            }
            None => {
                break ("claude shim disconnected".to_owned(), None);
            }
        }
    };
    session.last_words.send_modify(|words| {
        words.stdout_ended = true;
        words.stderr_ended = true;
    });
    session.close(reason, observer.as_deref()).await;
    if let Some(seq) = exited_seq {
        let flushed = match &observer {
            Some(observer) => observer.flush_durably().await,
            None => true,
        };
        if flushed {
            let _ = shim.send_frame(&akort_shim::ClientFrame::Ack { seq }).await;
        } else {
            tracing::warn!(
                session = %session.external_session_id,
                seq,
                "durable flush failed; withholding shim Exited ack"
            );
        }
    }
}

#[cfg(unix)]
fn safe_ack_seq(
    max_completed_seq: u64,
    stdout_pending_start: Option<u64>,
    stderr_pending_start: Option<u64>,
    unflushed_stdout_start: Option<u64>,
) -> u64 {
    let earliest_pending = [
        stdout_pending_start,
        stderr_pending_start,
        unflushed_stdout_start,
    ]
    .into_iter()
    .flatten()
    .min();
    match earliest_pending {
        Some(start) => max_completed_seq.min(start.saturating_sub(1)),
        None => max_completed_seq,
    }
}

#[cfg(unix)]
async fn wait_shim_exit(
    exited_rx: &mut watch::Receiver<Option<ShimExit>>,
    grace: Duration,
) -> Option<ShimExit> {
    tokio::time::timeout(grace, exited_rx.wait_for(|state| state.is_some()))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|state| state.clone())
}

async fn drain_io_tasks(session: &Session, grace: Duration) {
    let tasks: Vec<_> = session.io_tasks.lock().drain(..).collect();
    for task in tasks {
        let abort = task.abort_handle();
        if tokio::time::timeout(grace, task).await.is_err() {
            abort.abort();
        }
    }
}

/// [`write_line`] that reports in `taken` how many bytes the pipe took, also when it fails.
async fn write_counted(
    pipe: &mut ChildStdin,
    line: &[u8],
    taken: &mut usize,
) -> std::io::Result<()> {
    while *taken < line.len() {
        match pipe.write(&line[*taken..]).await? {
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            written => *taken += written,
        }
    }
    pipe.flush().await
}

async fn write_line(pipe: &mut ChildStdin, line: &[u8]) -> std::io::Result<()> {
    pipe.write_all(line).await?;
    pipe.flush().await
}

async fn send_interrupt(session: &Session) -> Result<(), PoolError> {
    let mut line = json!({
        "type": "control_request",
        "request_id": uuid::Uuid::now_v7().to_string(),
        "request": { "subtype": "interrupt" },
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');
    match &session.transport {
        SessionTransport::Direct { stdin, .. } => {
            let mut stdin = stdin.lock().await;
            let pipe = stdin
                .as_mut()
                .ok_or_else(|| PoolError::Launch("claude: session stdin closed".into()))?;
            write_line(pipe, &line)
                .await
                .map_err(|error| PoolError::Launch(format!("claude: interrupt: {error}")))
        }
        #[cfg(unix)]
        SessionTransport::Shim(shim) => {
            let _stdin_guard = shim.stdin_lock.lock().await;
            let tag = format!("{SHIM_INTERRUPT_TAG_PREFIX}{}", uuid::Uuid::now_v7());
            shim.send_stdin(tag, line)
                .await
                .map(|_| ())
                .map_err(|unsent| {
                    PoolError::Launch(format!("claude: interrupt: {}", unsent.reason))
                })
        }
    }
}

async fn drain_stderr(session: Arc<Session>, stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::debug!(session = %session.external_session_id, stderr = %redact_bearers(&line), "claude");
        session.note_stderr(&line);
    }
    session
        .last_words
        .send_modify(|words| words.stderr_ended = true);
}

/// Parses claude's stream-json stdout in order, reporting each event for the turn claude is running.
async fn read_stream(
    session: Arc<Session>,
    stdout: ChildStdout,
    observer: Option<Arc<dyn TurnObserver>>,
) {
    let mut lines = BufReader::new(stdout).lines();
    let reason = loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break "claude exited".to_owned(),
            Err(error) => break format!("claude stdout: {error}"),
        };
        session.last_words.send_modify(|words| words.spoke = true);
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            tracing::debug!(session = %session.external_session_id, line = %redact_bearers(&line), "unparsed claude output");
            continue;
        };
        handle_event(&session, &event, observer.as_deref()).await;
    };
    session
        .last_words
        .send_modify(|words| words.stdout_ended = true);
    session.close(reason, observer.as_deref()).await;
}

async fn handle_event(session: &Session, event: &Value, observer: Option<&dyn TurnObserver>) {
    let running = {
        let mut book = session.book.lock();
        book.queue.front_mut().map(|queued| {
            note_evidence(&mut queued.evidence, event);
            note_turn_models(&mut queued.reported_models, event);
            queued.attempt.clone()
        })
    };
    match (str_at(event, "type"), str_at(event, "subtype")) {
        (Some("system"), Some("init")) => {
            let reported = str_at(event, "session_id");
            if reported != Some(session.external_session_id.as_str()) {
                tracing::warn!(
                    expected = %session.external_session_id,
                    ?reported,
                    "claude init reported a different session id"
                );
            }
            if let Some(reported) = str_at(event, "model").filter(|model| !model.is_empty()) {
                reported.clone_into(&mut session.model.lock());
            }
        }
        (Some("assistant"), _) => {
            if let Some(context) = main_loop_context(event) {
                session.book.lock().context_tokens = context;
            }
            let (Some(attempt), Some(observer)) = (running, observer) else {
                return;
            };
            let blocks = event
                .pointer("/message/content")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for block in blocks {
                match str_at(block, "type") {
                    Some("text") => {
                        if let Some(text) = str_at(block, "text") {
                            observer.on_text(&session.agent_id, &attempt, text).await;
                        }
                    }
                    Some("tool_use") => {
                        let call = ToolCallEvent {
                            id: str_at(block, "id").unwrap_or_default().to_owned(),
                            name: str_at(block, "name").unwrap_or_default().to_owned(),
                            arguments_json: block
                                .get("input")
                                .map_or_else(|| "{}".to_owned(), Value::to_string),
                        };
                        observer
                            .on_tool_call(&session.agent_id, &attempt, call)
                            .await;
                    }
                    _ => {}
                }
            }
        }
        (Some("rate_limit_event"), _) => {
            let windows = parse_rate_limit_telemetry(event, Utc::now());
            if let (false, Some(observer)) = (windows.is_empty(), observer) {
                observer
                    .on_quota_telemetry(&session.identity.account_key, windows)
                    .await;
            }
        }
        (Some("result"), subtype) => settle(session, event, subtype, observer).await,
        _ => {}
    }
}

/// The real quota window a `rate_limit_event` reports, whatever its status; nothing when it carries no utilization, remaining/limit or rejection.
fn parse_rate_limit_telemetry(event: &Value, measured_at: DateTime<Utc>) -> Vec<QuotaWindowSample> {
    let Some(info) = event.get("rate_limit_info") else {
        return Vec::new();
    };
    let window_key = match info.get("rateLimitType").and_then(Value::as_str) {
        Some(kind @ ("five_hour" | "seven_day")) => kind,
        // A per-model sub-window keeps its own key so it never overwrites the overall seven-day window.
        Some(kind)
            if kind.strip_prefix("seven_day_").is_some_and(|model| {
                !model.is_empty()
                    && model
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            }) =>
        {
            kind
        }
        _ => return Vec::new(),
    };
    let number = |name: &str| {
        info.get(name)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
    };
    let used_fraction = match number("utilization") {
        Some(utilization) if utilization >= 0.0 => utilization.min(1.0),
        Some(_) => return Vec::new(),
        None if str_at(info, "status") == Some("rejected") => 1.0,
        None => match (number("remaining"), number("limit")) {
            (Some(remaining), Some(limit)) if limit > 0.0 => {
                (1.0 - remaining / limit).clamp(0.0, 1.0)
            }
            _ => return Vec::new(),
        },
    };
    let resets_at = info
        .get("resetsAt")
        .or_else(|| info.get("resets_at"))
        .and_then(Value::as_i64)
        .and_then(epoch_to_utc);
    vec![QuotaWindowSample {
        window_key: window_key.to_owned(),
        used_fraction,
        resets_at,
        measured_at,
    }]
}

/// Input + cache-read + cache-write of a main-loop assistant message; subagent (sidechain) requests have their own context.
fn main_loop_context(event: &Value) -> Option<u64> {
    if is_sidechain(event) {
        return None;
    }
    let usage = event.pointer("/message/usage")?;
    let tokens = |field: &str| usage.get(field).and_then(Value::as_u64).unwrap_or(0);
    Some(
        tokens("input_tokens")
            + tokens("cache_read_input_tokens")
            + tokens("cache_creation_input_tokens"),
    )
}

fn is_sidechain(event: &Value) -> bool {
    event
        .get("parent_tool_use_id")
        .is_some_and(|id| !id.is_null())
        || event.get("isSidechain").and_then(Value::as_bool) == Some(true)
}

/// Folds one stream event into the running attempt's evidence: failures record it, a healthy main-loop event clears it.
fn note_evidence(evidence: &mut Evidence, event: &Value) {
    match (str_at(event, "type"), str_at(event, "subtype")) {
        (Some("system"), Some("api_retry")) => {
            evidence.retry_status = event
                .get("error_status")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok());
            evidence.retry_delay_ms = event.get("retry_delay_ms").and_then(Value::as_u64);
            if let Some(code) = str_at(event, "error") {
                evidence.error_code = Some(code.to_owned());
            }
        }
        (Some("rate_limit_event"), _) => {
            let info = event.get("rate_limit_info");
            let field = |name: &str| info.and_then(|info| info.get(name));
            if field("status").and_then(Value::as_str) == Some("rejected") {
                evidence.rejected_limit = Some(RejectedLimit {
                    resets_at: field("resetsAt")
                        .and_then(Value::as_i64)
                        .and_then(epoch_to_utc),
                    window: match field("rateLimitType").and_then(Value::as_str) {
                        Some("five_hour") => Some(QuotaWindowKind::FiveHour),
                        Some(kind) if kind.starts_with("seven_day") => {
                            Some(QuotaWindowKind::Weekly)
                        }
                        _ => None,
                    },
                });
            } else {
                *evidence = Evidence::default();
            }
        }
        (Some("assistant"), _) => match str_at(event, "error") {
            Some(code) => evidence.error_code = Some(code.to_owned()),
            None if !is_sidechain(event) => *evidence = Evidence::default(),
            None => {}
        },
        _ => {}
    }
}

fn note_model(models: &mut Vec<String>, model: Option<&str>) {
    if let Some(model) = model.filter(|model| !model.is_empty())
        && !models.iter().any(|seen| seen == model)
    {
        models.push(model.to_owned());
    }
}

/// Collects the provider-reported model of an `assistant` or `result` event for the running attempt.
fn note_turn_models(models: &mut Vec<String>, event: &Value) {
    match str_at(event, "type") {
        Some("assistant") => note_model(
            models,
            event.pointer("/message/model").and_then(Value::as_str),
        ),
        Some("result") => {
            note_model(models, str_at(event, "model"));
            if let Some(usage) = event.get("modelUsage").and_then(Value::as_object) {
                for model in usage.keys() {
                    note_model(models, Some(model));
                }
            }
        }
        _ => {}
    }
}

/// Epoch seconds, or milliseconds when the value is too large to be seconds.
fn epoch_to_utc(raw: i64) -> Option<DateTime<Utc>> {
    let seconds = if raw > 100_000_000_000 {
        raw / 1000
    } else {
        raw
    };
    DateTime::from_timestamp(seconds, 0)
}

async fn settle(
    session: &Session,
    event: &Value,
    subtype: Option<&str>,
    observer: Option<&dyn TurnObserver>,
) {
    let usage = event.get("usage").map(|usage| {
        let tokens = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64);
        let cache_write = tokens("/cache_creation_input_tokens").unwrap_or(0);
        let call = CallUsage {
            uncached_input_tokens: tokens("/input_tokens").unwrap_or(0),
            cached_read_tokens: tokens("/cache_read_input_tokens").unwrap_or(0),
            // Without claude's per-TTL split every write is the default 5m ephemeral cache.
            cache_write_5m_tokens: tokens("/cache_creation/ephemeral_5m_input_tokens")
                .unwrap_or(cache_write),
            cache_write_1h_tokens: tokens("/cache_creation/ephemeral_1h_input_tokens").unwrap_or(0),
            output_tokens: tokens("/output_tokens").unwrap_or(0),
            ..CallUsage::default()
        };
        (
            call.uncached_input_tokens + cache_write + call.cached_read_tokens,
            call,
        )
    });
    let (settled, next_cancelled, samples, evidence) = {
        let mut book = session.book.lock();
        let Some(mut settled) = book.queue.pop_front() else {
            tracing::warn!(session = %session.external_session_id, "claude result with no delivered turn");
            return;
        };
        let evidence = std::mem::take(&mut settled.evidence);
        let mut models = std::mem::take(&mut settled.reported_models);
        let session_model = session.model.lock().clone();
        if !session_model.is_empty() && !models.iter().any(|seen| seen == &session_model) {
            models.push(session_model);
        }
        let elapsed = Duration::from_millis(
            event
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
        let samples = if usage.is_some() || !models.is_empty() {
            if let Some((billed_input, _)) = &usage {
                book.cumulative_input_tokens += billed_input;
            }
            let (context_tokens, cumulative_input_tokens) =
                (book.context_tokens, book.cumulative_input_tokens);
            let mut samples: Vec<UsageSample> = models
                .iter()
                .enumerate()
                .skip(1)
                .map(|(idx, model)| UsageSample {
                    context_tokens,
                    cumulative_input_tokens,
                    elapsed,
                    session: Some(session.identity.clone()),
                    call: Some(CallUsage {
                        call_key: format!("{}#model-{idx}", settled.attempt.intent_key),
                        model_key: model.clone(),
                        ..CallUsage::default()
                    }),
                })
                .collect();
            let call = usage.map(|(_, call)| call).unwrap_or_default();
            samples.push(UsageSample {
                context_tokens,
                cumulative_input_tokens,
                elapsed,
                session: Some(session.identity.clone()),
                call: Some(CallUsage {
                    call_key: settled.attempt.intent_key.clone(),
                    model_key: models.first().cloned().unwrap_or_default(),
                    ..call
                }),
            });
            samples
        } else {
            Vec::new()
        };
        let next_cancelled = book.queue.front().is_some_and(|next| next.cancel_requested);
        (settled, next_cancelled, samples, evidence)
    };
    if next_cancelled && let Err(error) = send_interrupt(session).await {
        tracing::warn!(session = %session.external_session_id, %error, "could not interrupt a cancelled turn");
    }
    let Some(observer) = observer else {
        return;
    };
    for sample in samples {
        observer
            .on_attempt_usage(&session.agent_id, &settled.attempt, sample)
            .await;
    }
    let failed = event.get("is_error").and_then(Value::as_bool) == Some(true)
        || subtype.is_some_and(|subtype| subtype != "success");
    if !settled.cancel_requested
        && let Some(signal) = provider_signal(event, &evidence)
    {
        observer
            .on_provider_error(&session.agent_id, &settled.attempt, signal)
            .await;
    }
    let outcome = match (settled.cancel_requested, failed) {
        (true, _) => TurnOutcome::Cancelled,
        (false, true) => TurnOutcome::Failed(
            failure_text(event)
                .or_else(|| subtype.map(str::to_owned))
                .unwrap_or_else(|| "claude turn failed".to_owned()),
        ),
        (false, false) => TurnOutcome::Completed,
    };
    observer
        .on_turn_settled(&session.agent_id, &settled.attempt, outcome)
        .await;
}

const NETWORK_MARKERS: [&str; 7] = [
    "econnreset",
    "econnrefused",
    "enotfound",
    "etimedout",
    "connection error",
    "unable to connect",
    "request timed out",
];

/// The failed `result`'s message: `result`, else the SDK's `errors[]`.
fn failure_text(event: &Value) -> Option<String> {
    let text = str_at(event, "result")
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    text.or_else(|| {
        let errors: Vec<&str> = event
            .get("errors")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!errors.is_empty()).then(|| errors.join("; "))
    })
}

/// The HTTP status an SDK assistant error code stands for.
fn code_status(code: &str) -> Option<u16> {
    match code {
        "rate_limit" => Some(429),
        "authentication_failed" => Some(401),
        "billing_error" => Some(402),
        "invalid_request" => Some(400),
        "server_error" => Some(500),
        _ => None,
    }
}

/// The provider evidence behind a failed `result`, structured fields first and message text last; `None` for failures claude itself reports (turn limits, tool errors).
fn provider_signal(event: &Value, evidence: &Evidence) -> Option<ProviderSignal> {
    if event.get("is_error").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let text = failure_text(event).unwrap_or_default();
    let code = evidence.error_code.as_deref();
    let status = event
        .get("api_error_status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .or_else(|| code.and_then(code_status))
        .or(evidence.retry_status)
        .or_else(|| api_error_status(&text));
    let mut signal = ProviderSignal {
        http_status: status,
        retry_after_ms: evidence.retry_delay_ms,
        credential_rejected: matches!(status, Some(401 | 403)) || code == Some("billing_error"),
        invalid_route: code == Some("invalid_request"),
        ..ProviderSignal::default()
    };
    if matches!(status, None | Some(429)) {
        let limit = evidence.rejected_limit.as_ref();
        let reset = limit
            .and_then(|limit| limit.resets_at)
            .map(|at| (at, limit.and_then(|limit| limit.window)))
            .or_else(|| usage_limit_reset(&text).map(|at| (at, Some(QuotaWindowKind::FiveHour))));
        if limit.is_some() || reset.is_some() {
            signal.http_status = Some(429);
            if let Some((resets_at, window)) = reset {
                signal.resets_at = Some(resets_at);
                signal.quota_window = window;
            }
            "claude:rate_limit".clone_into(&mut signal.reason_code);
            return Some(signal);
        }
    }
    match status {
        Some(status) => signal.reason_code = format!("claude:{status}"),
        None => {
            let lowered = text.to_ascii_lowercase();
            if !NETWORK_MARKERS
                .iter()
                .any(|marker| lowered.contains(marker))
            {
                return None;
            }
            signal.network_failure = true;
            "claude:network".clone_into(&mut signal.reason_code);
        }
    }
    Some(signal)
}

/// The status of claude's `API Error: <status> …` result text.
fn api_error_status(text: &str) -> Option<u16> {
    let rest = text.strip_prefix("API Error: ")?;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// The reset instant of claude's `Claude AI usage limit reached|<epoch seconds>` result text.
fn usage_limit_reset(text: &str) -> Option<DateTime<Utc>> {
    let (head, epoch) = text.split_once('|')?;
    head.contains("usage limit reached")
        .then(|| DateTime::from_timestamp(epoch.trim().parse().ok()?, 0))?
}

fn str_at<'v>(value: &'v Value, field: &str) -> Option<&'v str> {
    value.get(field).and_then(Value::as_str)
}

pub(crate) const CLAUDE_COMPETING_ORCHESTRATION_TOOLS: &[&str] = &[
    "Agent",
    "Task",
    "TaskCreate",
    "TaskUpdate",
    "TaskList",
    "TaskGet",
    "TaskOutput",
    "TaskStop",
    "TodoWrite",
    "EnterPlanMode",
    "ExitPlanMode",
    "EnterWorktree",
    "ExitWorktree",
    "CronCreate",
    "CronDelete",
    "CronList",
    "ScheduleWakeup",
    "RemoteTrigger",
    "SendMessage",
    "TeamCreate",
    "TeamDelete",
];
pub(crate) const CLAUDE_WRITE_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

pub fn claude_disallowed_tools(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut tools = CLAUDE_COMPETING_ORCHESTRATION_TOOLS.to_vec();
    if role.is_some_and(role_is_read_only) {
        tools.extend_from_slice(CLAUDE_WRITE_TOOLS);
    }
    tools
}

pub fn claude_disallowed_tools_arg(role: Option<CanonicalRole>) -> String {
    claude_disallowed_tools(role).join(",")
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    pub const CLAUDE_COMPETING_ORCHESTRATION_TOOLS: &[&str] =
        super::CLAUDE_COMPETING_ORCHESTRATION_TOOLS;
    pub const CLAUDE_WRITE_TOOLS: &[&str] = super::CLAUDE_WRITE_TOOLS;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use akort_daemon_containment::containment::ContainmentPolicy;
    use akort_daemon_kernel::test_support as ts;
    use akort_daemon_kernel::test_support::TempDir;
    use akort_providers::pool::Prepared;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> (TempDir, ClaudeCli, SessionKey, LaunchSpec) {
        let dir = TempDir::new("claude-home");
        let state_dir = dir.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let cli = ClaudeCli::new(
            Arc::new(ProcfsHost),
            ClaudeConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: Some(state_dir),
                containment: ContainmentPolicy::new()
                    .with_bwrap_binary(dir.0.join("no-such-bwrap"))
                    .with_allow_uncontained_local_workers(true),
                mcp_bridge: Some(McpBridge {
                    command: "/bin/true".into(),
                    args: Vec::new(),
                }),
                ..ClaudeConfig::default()
            },
        );
        let key = ts::key("a1", "claude", "acct");
        let spec = LaunchSpec {
            cwd: dir.0.clone(),
            ..LaunchSpec::default()
        };
        (dir, cli, key, spec)
    }

    fn rate_limit(info: Value) -> Vec<QuotaWindowSample> {
        let event = json!({"type": "rate_limit_event", "rate_limit_info": info});
        parse_rate_limit_telemetry(&event, DateTime::from_timestamp(1_700_000_000, 0).unwrap())
    }

    #[test]
    fn safe_ack_seq_holds_back_until_incomplete_multichunk_lines_finish() {
        assert_eq!(safe_ack_seq(5, None, None, None), 5);
        assert_eq!(safe_ack_seq(5, Some(3), None, None), 2);
        assert_eq!(safe_ack_seq(5, Some(1), None, None), 0);
        assert_eq!(safe_ack_seq(8, Some(6), Some(4), None), 3);
        assert_eq!(safe_ack_seq(8, None, None, None), 8);
    }

    #[test]
    fn safe_ack_seq_holds_back_across_stderr_until_unflushed_stdout_clears() {
        assert_eq!(safe_ack_seq(4, None, None, Some(4)), 3);
        assert_eq!(safe_ack_seq(5, None, None, Some(4)), 3);
        assert_eq!(safe_ack_seq(7, None, Some(6), Some(4)), 3);
        assert_eq!(safe_ack_seq(7, Some(3), None, Some(4)), 2);
        assert_eq!(safe_ack_seq(7, None, None, Some(1)), 0);
        assert_eq!(safe_ack_seq(8, None, None, None), 8);
    }

    #[tokio::test]
    async fn deliver_turn_fails_fast_when_shim_reader_exited_while_parked() {
        let (_dir, cli, key, _spec) = fixture();
        let id = uuid::Uuid::now_v7().simple().to_string();
        let sock_dir = TempDir(PathBuf::from(format!("/tmp/akf9-{}", &id[id.len() - 8..])));
        std::fs::create_dir_all(&sock_dir.0).unwrap();
        let sock = sock_dir.0.join("exited.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let bind_token = "bind:f998-parked".to_owned();
        let server_token = bind_token.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = akort_shim::proto::read_client_frame(&mut stream)
                .await
                .unwrap();
            akort_shim::proto::write_shim_frame(
                &mut stream,
                &akort_shim::ShimFrame::Welcome {
                    version: akort_shim::PROTOCOL_VERSION,
                    mode: akort_shim::StdioMode::Pipe,
                    shim_pid: std::process::id(),
                    child_pid: Some(99999),
                    bind_token: server_token,
                    label: "sess-f998".into(),
                    acked_seq: 0,
                    next_seq: 1,
                    stdin_tags: Vec::new(),
                    exited: Some(akort_shim::ExitStatusInfo {
                        code: Some(0),
                        signal: None,
                    }),
                },
            )
            .await
            .unwrap();
            akort_shim::proto::write_shim_frame(
                &mut stream,
                &akort_shim::ShimFrame::Exited {
                    seq: 1,
                    exit: akort_shim::ExitStatusInfo {
                        code: Some(0),
                        signal: None,
                    },
                },
            )
            .await
            .unwrap();
            // Keep the server socket open so write_client_frame still succeeds while the reader has already exited.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let (client, _welcome) = akort_shim::client::ShimClient::connect(&sock, &bind_token)
            .await
            .unwrap();
        let session = build_shim_session(
            &key,
            1,
            "sess-f998".into(),
            "claude".into(),
            client,
            None,
            None,
            ReaderGate::Parked,
            BTreeMap::new(),
            None,
        );
        let SessionTransport::Shim(shim) = &session.transport else {
            panic!("expected shim transport");
        };
        let mut exited_rx = shim.exited.subscribe();
        tokio::time::timeout(
            Duration::from_secs(2),
            exited_rx.wait_for(|state| state.is_some()),
        )
        .await
        .expect("reader observed Exited")
        .unwrap();
        assert!(
            session.book.lock().closed.is_none(),
            "parked consumer has not closed TurnBook yet"
        );

        let direct_err = tokio::time::timeout(
            Duration::from_secs(2),
            shim.send_stdin("intent-direct".into(), b"hello\n".to_vec()),
        )
        .await
        .expect("send_stdin must not hang after reader exited")
        .unwrap_err();
        assert!(direct_err.unwritten, "{direct_err:?}");

        cli.sessions
            .lock()
            .insert(bind_token.clone(), session.clone());
        let launch = SessionLaunch {
            pid: None,
            start_identity: None,
            external_session_id: "sess-f998".into(),
            control_channel_uri: None,
            session_bind_token: bind_token,
            process_group_token: None,
        };
        let request = TurnRequest {
            attempt: TurnAttempt {
                intent_key: "intent-f998".into(),
                turn_id: "turn-f998".into(),
                turn_generation: 1,
            },
            thread_id: "thread-f998".into(),
            text: "hello".into(),
            replay: None,
        };
        let err = tokio::time::timeout(Duration::from_secs(2), cli.deliver_turn(&launch, &request))
            .await
            .expect("deliver_turn must fail fast instead of hanging")
            .unwrap_err();
        assert!(matches!(err, PoolError::NeverRan(_)), "{err:?}");
        server.abort();
    }

    #[tokio::test]
    async fn in_flight_send_stdin_wakes_when_shim_reader_aborts() {
        let (_dir, _cli, key, _spec) = fixture();
        let id = uuid::Uuid::now_v7().simple().to_string();
        let sock_dir = TempDir(PathBuf::from(format!("/tmp/akf9-{}", &id[id.len() - 8..])));
        std::fs::create_dir_all(&sock_dir.0).unwrap();
        let sock = sock_dir.0.join("abort.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let bind_token = "bind:f998-abort".to_owned();
        let server_token = bind_token.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = akort_shim::proto::read_client_frame(&mut stream)
                .await
                .unwrap();
            akort_shim::proto::write_shim_frame(
                &mut stream,
                &akort_shim::ShimFrame::Welcome {
                    version: akort_shim::PROTOCOL_VERSION,
                    mode: akort_shim::StdioMode::Pipe,
                    shim_pid: std::process::id(),
                    child_pid: Some(99999),
                    bind_token: server_token,
                    label: "sess-abort".into(),
                    acked_seq: 0,
                    next_seq: 1,
                    stdin_tags: Vec::new(),
                    exited: None,
                },
            )
            .await
            .unwrap();
            // Read the Stdin frame but deliberately never answer so the caller is parked in waiters.
            let _ = akort_shim::proto::read_client_frame(&mut stream).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let (client, _welcome) = akort_shim::client::ShimClient::connect(&sock, &bind_token)
            .await
            .unwrap();
        let session = build_shim_session(
            &key,
            1,
            "sess-abort".into(),
            "claude".into(),
            client,
            None,
            None,
            ReaderGate::Armed,
            BTreeMap::new(),
            None,
        );
        let SessionTransport::Shim(shim) = &session.transport else {
            panic!("expected shim transport");
        };
        let shim_for_send = shim.clone();
        let send_task = tokio::spawn(async move {
            shim_for_send
                .send_stdin("intent-inflight".into(), b"hello\n".to_vec())
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !shim
                .pending_stdin
                .lock()
                .waiters
                .contains_key("intent-inflight")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiter registered");

        session.abort_io_tasks();
        let err = tokio::time::timeout(Duration::from_secs(2), send_task)
            .await
            .expect("in-flight send_stdin must wake on reader abort")
            .unwrap()
            .unwrap_err();
        assert!(!err.unwritten, "{err:?}");
        assert!(shim.pending_stdin.lock().closed);
        server.abort();
    }

    #[test]
    fn rate_limit_telemetry_reads_allowed_statuses_per_window() {
        for status in ["allowed", "allowed_warning"] {
            let five = rate_limit(json!({
                "status": status, "rateLimitType": "five_hour",
                "utilization": 0.42, "resetsAt": 1_800_000_000
            }));
            assert_eq!(five.len(), 1);
            assert_eq!(five[0].window_key, "five_hour");
            assert_eq!(five[0].used_fraction, 0.42);
            assert_eq!(
                five[0].resets_at,
                DateTime::from_timestamp(1_800_000_000, 0)
            );
            assert_eq!(
                five[0].measured_at,
                DateTime::from_timestamp(1_700_000_000, 0).unwrap()
            );
        }
        let seven = rate_limit(json!({
            "status": "allowed_warning", "rateLimitType": "seven_day_sonnet",
            "utilization": 0.9, "resetsAt": 1_800_000_000_000_i64
        }));
        assert_eq!(seven[0].window_key, "seven_day_sonnet");
        assert_eq!(seven[0].used_fraction, 0.9);
        assert_eq!(
            seven[0].resets_at,
            DateTime::from_timestamp(1_800_000_000, 0)
        );
        let overall = rate_limit(json!({
            "status": "allowed", "rateLimitType": "seven_day", "utilization": 0.1
        }));
        assert_eq!(overall[0].window_key, "seven_day");
        for kind in [
            "seven_day_",
            "seven_day_Opus",
            "seven_day_../x",
            "seven_days",
        ] {
            assert!(
                rate_limit(json!({"status": "allowed", "rateLimitType": kind, "utilization": 0.1}))
                    .is_empty(),
                "{kind}"
            );
        }
    }

    #[test]
    fn rate_limit_telemetry_rejected_without_utilization_is_full() {
        let windows = rate_limit(json!({
            "status": "rejected", "rateLimitType": "seven_day", "resetsAt": 1_800_000_000
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_fraction, 1.0);
    }

    #[test]
    fn rate_limit_telemetry_derives_from_remaining_and_limit() {
        let windows = rate_limit(json!({
            "status": "allowed", "rateLimitType": "five_hour", "remaining": 25.0, "limit": 100.0
        }));
        assert_eq!(windows[0].used_fraction, 0.75);
        let zero_limit = rate_limit(json!({
            "status": "allowed", "rateLimitType": "five_hour", "remaining": 0.0, "limit": 0.0
        }));
        assert!(zero_limit.is_empty());
    }

    #[test]
    fn rate_limit_telemetry_never_fabricates() {
        assert!(rate_limit(json!({"status": "allowed", "rateLimitType": "five_hour"})).is_empty());
        assert!(
            rate_limit(
                json!({"status": "allowed", "rateLimitType": "five_hour", "utilization": -0.1})
            )
            .is_empty()
        );
        assert!(rate_limit(json!({"status": "rejected", "rateLimitType": "overage"})).is_empty());
        assert!(rate_limit(json!({"status": "rejected"})).is_empty());
        let no_info = json!({"type": "rate_limit_event"});
        assert!(parse_rate_limit_telemetry(&no_info, Utc::now()).is_empty());
    }

    async fn assert_refused(cli: &ClaudeCli, key: &SessionKey, spec: &LaunchSpec, needle: &str) {
        let binding = SessionBinding::fresh(Prepared::default());
        let result = cli.spawn(key, spec, &binding).await;
        assert!(
            matches!(&result, Err(PoolError::LaunchRefused(msg)) if msg.contains(needle)),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn live_claude_symlink_into_isolated_home_is_refused() {
        let (dir, cli, key, mut spec) = fixture();
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let home = dir.0.join("state/agent-home/a1");
        std::fs::create_dir_all(home.join("inner")).unwrap();
        std::os::unix::fs::symlink(home.join("inner"), user.join(".claude")).unwrap();
        spec.env.insert("HOME".into(), user.display().to_string());
        assert_refused(&cli, &key, &spec, "overlaps the live CLI home").await;

        std::fs::remove_file(user.join(".claude")).unwrap();
        std::os::unix::fs::symlink(&home, user.join(".claude")).unwrap();
        assert_refused(&cli, &key, &spec, "overlaps the live CLI home").await;
    }

    #[tokio::test]
    async fn live_codex_symlink_into_claude_config_dir_is_refused() {
        let (dir, cli, key, mut spec) = fixture();
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let config_dir = dir.0.join("isolated-claude");
        std::fs::create_dir_all(config_dir.join("sub")).unwrap();
        std::os::unix::fs::symlink(config_dir.join("sub"), user.join(".codex")).unwrap();
        spec.env.insert("HOME".into(), user.display().to_string());
        spec.env.insert(
            ENV_CLAUDE_CONFIG_DIR.into(),
            config_dir.display().to_string(),
        );
        assert_refused(&cli, &key, &spec, "overlaps the live CLI home").await;
    }

    #[tokio::test]
    async fn claude_config_dir_symlink_into_live_claude_home_is_refused() {
        let (dir, cli, key, mut spec) = fixture();
        let user = dir.0.join("home");
        let live = user.join(".claude");
        std::fs::create_dir_all(live.join("sub")).unwrap();
        let linked = dir.0.join("linked-claude");
        std::os::unix::fs::symlink(live.join("sub"), &linked).unwrap();
        spec.env.insert("HOME".into(), user.display().to_string());
        spec.env
            .insert(ENV_CLAUDE_CONFIG_DIR.into(), linked.display().to_string());
        assert_refused(&cli, &key, &spec, "is a symlink").await;
    }

    struct TestProxy;

    impl akort_daemon_routing::routing::cliproxy::ProxyReader for TestProxy {
        fn auth_files<'a>(
            &'a self,
            _base_url: &'a str,
            _secret_ref: &'a str,
        ) -> akort_daemon_kernel::Io<
            'a,
            Result<
                Vec<akort_daemon_routing::routing::cliproxy::AuthFile>,
                akort_daemon_routing::routing::cliproxy::CliProxyError,
            >,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    async fn register_local_claude(state_dir: &Path, user: &Path, account_id: &str) -> PathBuf {
        std::fs::create_dir_all(state_dir).unwrap();
        let pool = akort_daemon_routing::routing::accounts::AccountPool::new(
            state_dir,
            Some(user),
            Arc::new(TestProxy),
        )
        .unwrap();
        let home = pool.prepare_local_home("claude", account_id).unwrap();
        let mut conn =
            rusqlite::Connection::open(state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE))
                .unwrap();
        akort_daemon_kernel::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        pool.register(
            &conn,
            &akort_daemon_routing::routing::accounts::NewAccount {
                account_id: account_id.into(),
                provider: "claude".into(),
                provider_account_id: format!("org-{account_id}"),
                priority: 0,
                binding: akort_daemon_routing::routing::accounts::Binding::Local {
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
    async fn relative_claude_config_dir_is_refused() {
        let (dir, cli, key, mut spec) = fixture();
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        spec.env.insert("HOME".into(), user.display().to_string());
        spec.env
            .insert(ENV_CLAUDE_CONFIG_DIR.into(), "relative/claude".into());
        assert_refused(&cli, &key, &spec, "must be an absolute path").await;
    }

    #[tokio::test]
    async fn swapped_claude_account_home_pin_is_refused() {
        let (dir, cli, key, mut spec) = fixture();
        let user = dir.0.join("home");
        std::fs::create_dir_all(&user).unwrap();
        let state_dir = dir.0.join("state");
        let home = register_local_claude(&state_dir, &user, &key.account_key).await;
        std::fs::remove_dir(&home).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        spec.env.insert("HOME".into(), user.display().to_string());
        assert_refused(&cli, &key, &spec, "was replaced").await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn contained_claude_launch_binds_only_the_verified_account_home() {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akcl-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&root).unwrap();
        let dir = TempDir(root.clone());
        let user = dir.0.join("home");
        let worktree = dir.0.join("w");
        let state_dir = dir.0.join("s");
        let bin = worktree.join("bin");
        for path in [&user, &worktree, &state_dir, &bin] {
            std::fs::create_dir_all(path).unwrap();
        }
        let fake_claude = bin.join("claude");
        std::fs::write(
            &fake_claude,
            "#!/bin/sh\nprintf '%s\\n' \"$CLAUDE_CONFIG_DIR\" > \"$AKORT_WORKTREE/claude-env\"\nprintf ready > \"$AKORT_WORKTREE/claude.ready\"\ncat >/dev/null\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_bwrap = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../daemon/daemon/tests/provider_adapters_e2e/fixtures/claude/fake-bwrap.sh");
        let cli = ClaudeCli::new(
            Arc::new(ProcfsHost),
            ClaudeConfig {
                binary: fake_claude,
                state_dir: Some(state_dir.clone()),
                containment: ContainmentPolicy::new().with_bwrap_binary(fake_bwrap),
                mcp_bridge: Some(McpBridge {
                    command: "/bin/true".into(),
                    args: Vec::new(),
                }),
                ..ClaudeConfig::default()
            },
        );
        let key = ts::key("a1", "claude", "acct");
        let mut spec = LaunchSpec {
            cwd: worktree.clone(),
            ..LaunchSpec::default()
        };
        let home = register_local_claude(&state_dir, &user, &key.account_key).await;
        let sock_dir = akort_daemon_containment::containment::ensure_agent_socket_dir(
            &state_dir,
            &key.agent_id,
        )
        .unwrap();
        let mcp_sock = sock_dir.join(MCP_SOCKET_FILE);
        let _mcp = std::os::unix::net::UnixListener::bind(&mcp_sock).unwrap();
        spec.env.insert("HOME".into(), user.display().to_string());
        spec.env
            .insert(ENV_CLAUDE_CONFIG_DIR.into(), home.display().to_string());
        let sandbox =
            build_sandbox_spec(&cli.config, &key, &spec, &sock_dir, &mcp_sock, &home, None);
        assert_eq!(sandbox.rw_paths, vec![home.clone()]);
        assert!(
            !sandbox
                .rw_paths
                .iter()
                .any(|path| path.starts_with(state_dir.join("agent-home")))
        );
        assert_eq!(
            sandbox
                .extra_env
                .get(ENV_CLAUDE_CONFIG_DIR)
                .map(String::as_str),
            Some(home.to_string_lossy().as_ref())
        );
        assert!(!std::path::Path::new(&state_dir.join("agent-home")).exists());

        let spec = LaunchSpec {
            cwd: worktree.clone(),
            env: [
                ("HOME".into(), user.display().to_string()),
                (ENV_CLAUDE_CONFIG_DIR.into(), home.display().to_string()),
            ]
            .into(),
            ..LaunchSpec::default()
        };
        let ready_path = worktree.join("claude.ready");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &ready_path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        // Read-write so the pipe never reports EOF before fake claude, which runs only after bwrap renamed its argv into place, writes it.
        let mut ready = tokio::net::unix::pipe::OpenOptions::new()
            .read_write(true)
            .open_receiver(&ready_path)
            .unwrap();
        let binding = SessionBinding::fresh(Prepared::default());
        let launch = cli
            .spawn(&key, &spec, &binding)
            .await
            .expect("account home launch succeeds");
        let mut signal = [0u8; 5];
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::io::AsyncReadExt::read_exact(&mut ready, &mut signal),
        )
        .await
        .expect("fake claude started inside fake bwrap")
        .unwrap();
        assert!(launch.pid.is_some());
        assert_eq!(
            cli.containment_mode(&launch),
            Some(ContainmentMode::Contained)
        );
        let argv: Vec<String> = std::fs::read_to_string(worktree.join("bwrap.argv"))
            .expect("fake bwrap recorded argv")
            .lines()
            .map(str::to_owned)
            .collect();
        let home_str = home.to_string_lossy().into_owned();
        let binds: Vec<&String> = argv
            .windows(3)
            .filter(|w| w[0] == "--bind" && w[1] == home_str && w[2] == home_str)
            .map(|w| &w[1])
            .collect();
        assert_eq!(binds.len(), 1, "argv: {argv:?}");
        assert!(
            argv.windows(3)
                .any(|w| w[0] == "--setenv" && w[1] == ENV_CLAUDE_CONFIG_DIR && w[2] == home_str),
            "argv: {argv:?}"
        );
        let agent_home = state_dir.join("agent-home");
        for window in argv.windows(3) {
            if window[0] == "--bind" || window[0] == "--ro-bind" {
                for endpoint in [&window[1], &window[2]] {
                    assert!(
                        !Path::new(endpoint).starts_with(&agent_home),
                        "unexpected mount of agent-home: {window:?}"
                    );
                }
            }
        }
        assert!(!agent_home.exists());
        cli.terminate(&launch).await.expect("terminate launch");
        assert!(!agent_home.exists());
        let seen = std::fs::read_to_string(worktree.join("claude-env"))
            .expect("fake claude recorded CLAUDE_CONFIG_DIR");
        assert_eq!(seen.trim(), home_str);
    }

    #[test]
    fn launch_args_suppress_competing_tools_and_writes_on_read_only_roles() {
        use akort_daemon_authz::authz::CanonicalRole;

        let config = ClaudeConfig::default();
        let bridge = McpBridge {
            command: "/opt/akort-mcp-bridge".into(),
            args: vec!["stdio".into()],
        };
        let sock = Path::new("/tmp/mcp.sock");
        let disallowed = |spec: &LaunchSpec| -> Vec<String> {
            let args = launch_args(&config, &bridge, sock, spec, None, "sess-1");
            let pos = args
                .iter()
                .position(|arg| arg == "--disallowedTools")
                .expect("--disallowedTools present");
            args[pos + 1]
                .split(',')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };

        for spec in [
            LaunchSpec::default(),
            LaunchSpec::default().with_role(CanonicalRole::Implementer),
            LaunchSpec::default().with_role(CanonicalRole::HighReasoningImplementer),
            LaunchSpec::default().with_role(CanonicalRole::Lead),
        ] {
            let list = disallowed(&spec);
            for blocked in ["Agent", "Task", "TodoWrite", "EnterPlanMode", "TeamCreate"] {
                assert!(list.iter().any(|t| t == blocked), "missing {blocked}");
            }
            for kept in ["Edit", "Write", "MultiEdit", "NotebookEdit", "Bash", "Read"] {
                assert!(!list.iter().any(|t| t == kept), "unexpected {kept}");
            }
        }

        for role in [
            CanonicalRole::Researcher,
            CanonicalRole::Reviewer,
            CanonicalRole::SpecReviewer,
            CanonicalRole::Watcher,
        ] {
            let list = disallowed(&LaunchSpec::default().with_role(role));
            for blocked in [
                "Agent",
                "Task",
                "TodoWrite",
                "EnterPlanMode",
                "Edit",
                "Write",
                "MultiEdit",
                "NotebookEdit",
            ] {
                assert!(
                    list.iter().any(|t| t == blocked),
                    "{role:?} missing {blocked}"
                );
            }
            for kept in ["Read", "Grep", "Glob", "Bash"] {
                assert!(
                    !list.iter().any(|t| t == kept),
                    "{role:?} unexpectedly blocked {kept}"
                );
            }
        }
    }

    #[test]
    fn build_sandbox_spec_grants_ro_state_file_for_folders_manifest() {
        let dir = TempDir::new("claude-manifest-sandbox");
        let manifest = dir.0.join("launch_context/folders-a1.json");
        let mut spec = LaunchSpec {
            cwd: dir.0.clone(),
            ..LaunchSpec::default()
        };
        spec.env.insert(
            ENV_FOLDERS_MANIFEST.into(),
            manifest.to_string_lossy().into_owned(),
        );
        let key = akort_daemon_kernel::test_support::key("a1", "claude", "acct");
        let sandbox = build_sandbox_spec(
            &ClaudeConfig::default(),
            &key,
            &spec,
            &dir.0.join("agent-sockets/a1"),
            &dir.0.join("agent-sockets/a1/mcp.sock"),
            &dir.0.join("agent-home/a1"),
            None,
        );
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
