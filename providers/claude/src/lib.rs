//! Official `claude` CLI: one contained `claude -p` stream-json subprocess per session, never PID-adopted.

#[cfg(unix)]
mod acks;
#[cfg(all(test, unix))]
mod acks_reader_tests;
#[cfg(all(test, unix))]
mod acks_tests;
mod adapter;
#[cfg(all(test, unix))]
mod delivery_tests;
mod launch;
mod launched;
mod models;
mod permissions;
#[cfg(all(test, unix))]
mod permissions_restart_tests;
#[cfg(all(test, unix))]
mod permissions_test_support;
#[cfg(all(test, unix))]
mod permissions_tests;
pub mod provider;
#[cfg(all(test, unix))]
mod reattach_tests;
mod session;
mod settle;
#[cfg(all(test, unix))]
mod settle_tests;
mod shim_io;
mod stream;
#[cfg(all(test, unix))]
mod tests;
mod upstream;

#[cfg(unix)]
use acks::{AckWindow, UNACKED_LIMIT};
pub use adapter::CLAUDE_API_BASE;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use launch::{CLAUDE_COMPETING_ORCHESTRATION_TOOLS, CLAUDE_WRITE_TOOLS};
#[cfg(all(test, unix))]
use launch::{build_sandbox_spec, launch_args};
pub use launch::{claude_disallowed_tools, claude_disallowed_tools_arg};
#[cfg(unix)]
use permissions::{EarlierReplies, REPLY_TAG_PREFIX, recover};
use permissions::{Permissions, Wiring, end_program, on_control};
#[cfg(unix)]
use session::{
    EarlierInput, PendingStdinAcks, PendingStdinCloseGuard, PendingStdinMap, ReaderGate, ShimExit,
    ShimStreamEvent, ShimTransport, StdinWaiter,
};
use session::{Enqueued, Evidence, Queued, Session, SessionTransport, TurnBook};
use settle::{
    ToolCalls, main_loop_context, note_evidence, note_tool_call, note_turn_models,
    parse_rate_limit_telemetry, report_tool_results, settle, str_at,
};
use shim_io::own_process_group;
#[cfg(all(test, unix))]
use shim_io::safe_ack_seq;
#[cfg(unix)]
use shim_io::{build_shim_session, connect_shim_with_retry, wait_shim_exit};
#[cfg(unix)]
use stream::handle_event;
use stream::{
    drain_io_tasks, drain_stderr, read_stream, runtime_ack_id, send_control, send_interrupt,
    user_message, write_counted,
};

#[cfg(unix)]
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
use akort_providers::lowest_version;
use akort_providers::permission::PermissionBroker;
#[cfg(unix)]
use akort_providers::pool::StrayProcess;
use akort_providers::pool::role_is_read_only;
use akort_providers::pool::{
    Ended, LaunchSpec, NotRun, PoolError, Prepared, QuotaWindowSample, ReattachRefused, Reattached,
    RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome,
    ToolCallEvent, ToolResultEvent, TurnAccepted, TurnAttempt, TurnObserver, TurnOutcome,
    TurnReconcile, TurnRequest, redact_bearers, terminate_verified,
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
/// As the thread names it.
const PROGRAM: &str = "Claude Code";
#[cfg(unix)]
const SHIM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the end of a session waits for the last words of what ran it.
const LAST_WORDS_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(unix)]
const SHIM_STREAM_CHANNEL_CAPACITY: usize = 256;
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
    /// Explicit `PATH` for non-Linux binary resolution and child environment.
    pub search_path: Option<OsString>,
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
            search_path: None,
        }
    }
}

pub struct ClaudeCli {
    host: Arc<dyn ProcessHost>,
    config: ClaudeConfig,
    observer: Option<Arc<dyn TurnObserver>>,
    permissions: Option<Arc<dyn PermissionBroker>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    /// Sessions without a shim, by bind token; they end with this daemon, so memory is enough.
    direct: Mutex<BTreeMap<String, launched::Launched>>,
}

impl Drop for ClaudeCli {
    fn drop(&mut self) {
        for session in self.sessions.get_mut().values() {
            session.abort_io_tasks();
        }
    }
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
            permissions: None,
            sessions: Mutex::new(BTreeMap::new()),
            direct: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Who decides claude's permission asks; without one every ask is denied.
    pub fn with_permissions(mut self, permissions: Arc<dyn PermissionBroker>) -> Self {
        self.permissions = Some(permissions);
        self
    }

    fn wiring(&self) -> Wiring {
        Wiring {
            observer: self.observer.clone(),
            permissions: self.permissions.clone(),
        }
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
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    pub const CLAUDE_COMPETING_ORCHESTRATION_TOOLS: &[&str] =
        super::CLAUDE_COMPETING_ORCHESTRATION_TOOLS;
    pub const CLAUDE_WRITE_TOOLS: &[&str] = super::CLAUDE_WRITE_TOOLS;
}
