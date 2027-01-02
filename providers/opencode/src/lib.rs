//! `opencode serve` v2 HTTP: one reconnectable host per account (per agent when contained) multiplexing its sessions.

mod adapter;
mod auth;
#[cfg(test)]
mod auth_tests;
mod home;
#[cfg(test)]
mod home_tests;
mod host;
mod host_start;
#[cfg(all(test, unix))]
mod keyless_tests;
mod launcher;
mod lifecycle;
#[cfg(unix)]
mod login_store;
#[cfg(all(test, unix))]
mod login_store_tests;
mod models;
#[cfg(all(test, unix))]
mod models_tests;
mod oauth_lease;
#[cfg(test)]
mod oauth_lease_tests;
mod permissions;
#[cfg(test)]
mod permissions_restart_tests;
#[cfg(test)]
mod permissions_test_support;
#[cfg(test)]
mod permissions_tests;
pub mod provider;
mod records;
mod serve;
mod server;
mod session;
#[cfg(test)]
mod session_model_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tool_result_tests;

pub use adapter::opencode_disabled_tools;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use adapter::{OPENCODE_COMPETING_ORCHESTRATION_TOOLS, OPENCODE_WRITE_TOOLS};
pub(crate) use adapter::{launch_directory, pump_events};
pub use host::OpenCodeHost;
pub(crate) use host::{
    ADOPTION_PROBES, Endpoint, HostRecord, PromptState, StoredBinding, akort_tag, authorization,
    digest_hex, failure, instance_dir_name, message_id_for, parse_host_uri, read_bindings_in_dir,
    session_id_for, session_title, tag_matches, write_durably,
};
#[cfg(test)]
pub(crate) use host::{HttpReply, query_escape};
pub(crate) use host_start::{HostStart, checkout_mounts};
pub use launcher::OpenCodeLauncher;
pub(crate) use launcher::{AgentHost, create_private_dir, free_port};
pub(crate) use permissions::Permissions;
#[cfg(test)]
pub(crate) use records::write_record;
pub(crate) use records::{agent_slot, binding_matches_launch, read_record};
pub use serve::ProcessServe;
pub(crate) use serve::{HttpClient, launch_error, launch_io_error, new_client, resolve_program};
pub use server::OpenCodeServe;
#[cfg(test)]
pub(crate) use session::Effect;
pub(crate) use session::{ActiveTurn, SessionSlot, Shared, SseDecoder, TurnState, failure_signal};

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use http::{Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::AbortHandle;

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_containment::containment::{
    ContainmentError, ContainmentPolicy, ENV_AGENT_TOKEN, ENV_MCP_SOCK, NetworkMode, SpawnIo,
    WorkerSandboxSpec, agent_home_dir, ensure_agent_home_dir, ensure_agent_socket_dir,
    is_os_ro_mounted, probe_containment_available, spawn_contained,
};
use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::session::ProviderSignal;
use akort_daemon_kernel::usage::{CallUsage, SampleSession, UsageSample};
use akort_providers::Observed;
use akort_providers::agent_endpoint::agent_mcp_endpoint;
use akort_providers::failure::{Failure, provider_signal, wait_ms};
use akort_providers::launch_env::{
    ENV_CHECKOUT_RW_DIRS, ENV_FOLDERS_MANIFEST, checkout_rw_dirs, launch_folder_env,
};
use akort_providers::permission::PermissionBroker;
use akort_providers::pool::role_is_read_only;
use akort_providers::pool::{
    AccountStamp, CancelOutcome, HandoffReplay, LaunchSpec, NotRun, PoolError, Prepared,
    ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey,
    SessionLaunch, StrayProcess, TerminateOutcome, ToolCallEvent, ToolResultEvent, TurnAccepted,
    TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile, TurnRequest, terminate_verified,
};
use akort_providers::sandbox_launch::{contained_launch_error, refuse_hidden_program};
use akort_providers::shared_host::{
    DurableBinding, HostBinding, HostInstance, HostLauncher, HostLookup, HostProof, Retired,
    SharedHostSupervisor, StartedHost, UnbindProof, terminate_detached,
};
use akort_providers::shim::{EGRESS_SOCKET_FILE, McpBridge};

const ACCEPTED_INTENTS_KEPT: usize = 256;
const BASIC_USER: &str = "opencode";
const PASSWORD_FILE: &str = "password";
const BINDINGS_FILE: &str = "bindings.json";
/// Who a host was started for and where it answers, so a reconnect can prove both.
const HOST_FILE: &str = "host.json";
pub(crate) const HOST_ISOLATION_VERSION: u32 = 3;
const SERVE_LOG_FILE: &str = "serve.log";
const CONTROL_SOCKET_FILE: &str = "control.sock";
const ENV_SERVER_PASSWORD: &str = "OPENCODE_SERVER_PASSWORD";
const ENV_CONFIG_CONTENT: &str = "OPENCODE_CONFIG_CONTENT";
const MCP_SERVER_NAME: &str = "akort";
/// `sun_path` holds 108 bytes including the terminating NUL.
const SUN_PATH_MAX: usize = 107;
/// Exports the password piped in on fd 9, so it is in neither bwrap's argv nor any sandbox-visible file.
const PASSWORD_EXEC: &str = "IFS= read -r OPENCODE_SERVER_PASSWORD <&9 || exit 1; exec 9<&-; export OPENCODE_SERVER_PASSWORD; exec \"$@\"";
/// How long a SIGTERMed host may take to be seen exiting before its stop is unverified.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// The host is an untrusted contained worker, so no reply may grow akortd without bound.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const FREE_PORT_ATTEMPTS: usize = 8;

/// Launch settings for the `opencode serve` hosts.
#[derive(Debug, Clone)]
pub struct OpenCodeConfig {
    pub binary: PathBuf,
    /// Daemon-private per-instance directories (password, host record, binding sidecar, serve log); never mounted into a sandbox.
    pub state_dir: PathBuf,
    /// Extra environment for the host, e.g. `XDG_DATA_HOME` to isolate one account's opencode data.
    pub env: BTreeMap<String, String>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
    /// How [`ProcessServe`] contains each agent's host; fails closed unless `allow_uncontained_local_workers`.
    pub containment: ContainmentPolicy,
    /// The stdio MCP server each session registers to reach its agent's `mcp.sock`; `None` registers none.
    pub mcp_bridge: Option<McpBridge>,
    /// Route the host's traffic through `agent-sockets/<agent_id>/egress.sock`; otherwise it is offline.
    pub egress_proxy: bool,
    /// The `akort-mcp-bridge` binary for the in-sandbox egress forwarder and control-socket ingress.
    pub bridge_path: Option<PathBuf>,
    /// Owns `agent-home/` and `agent-sockets/`; defaults to the parent of a `state_dir` named `opencode`.
    pub daemon_state_dir: Option<PathBuf>,
    /// Optional `akort-shim` binary for Inherit-mode host supervision (Unix only).
    pub shim_binary: Option<PathBuf>,
    /// Explicit `PATH` for non-Linux binary resolution and child environment.
    pub search_path: Option<OsString>,
}

impl OpenCodeConfig {
    fn daemon_state_dir(&self) -> &Path {
        if let Some(dir) = &self.daemon_state_dir {
            return dir;
        }
        match (self.state_dir.file_name(), self.state_dir.parent()) {
            (Some(name), Some(parent)) if name == "opencode" => parent,
            _ => &self.state_dir,
        }
    }

    /// The agent's MCP endpoint, as the launch names it or as the daemon lays it out.
    fn mcp_endpoint(
        &self,
        agent_id: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<String, PoolError> {
        let endpoint = match env
            .get(ENV_MCP_SOCK)
            .map(|endpoint| endpoint.trim())
            .filter(|endpoint| !endpoint.is_empty())
        {
            Some(endpoint) => endpoint.to_owned(),
            None => agent_mcp_endpoint(self.daemon_state_dir(), agent_id).map_err(|err| {
                PoolError::LaunchRefused(format!("opencode: no MCP endpoint for {agent_id}: {err}"))
            })?,
        };
        Ok(canonical_socket(endpoint))
    }
}

/// A Unix socket path with its parent resolved, as bubblewrap binds it at its canonical path.
#[cfg(unix)]
fn canonical_socket(endpoint: String) -> String {
    let path = Path::new(&endpoint);
    match (path.parent().map(std::fs::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent
            .join(name)
            .into_os_string()
            .into_string()
            .unwrap_or(endpoint),
        _ => endpoint,
    }
}

#[cfg(not(unix))]
fn canonical_socket(endpoint: String) -> String {
    endpoint
}

/// The `command` array opencode runs for the `akort` local MCP server.
fn bridge_command(bridge: &McpBridge, endpoint: &str) -> Vec<String> {
    std::iter::once(bridge.command.clone())
        .chain(bridge.args.iter().cloned())
        .chain(std::iter::once(endpoint.to_owned()))
        .collect()
}

/// `base` (a JSON object, or empty) with optional `mcp.akort` and suppressed `tools` entries forced to `false`.
fn config_content_with_policy(
    base: Option<&str>,
    mcp: Option<(&McpBridge, &str)>,
    role: Option<CanonicalRole>,
) -> Result<String, PoolError> {
    let mut content = match base {
        Some(base) => serde_json::from_str::<Value>(base).map_err(|err| {
            PoolError::LaunchRefused(format!("opencode: {ENV_CONFIG_CONTENT} is not JSON: {err}"))
        })?,
        None => json!({}),
    };
    let Some(root) = content.as_object_mut() else {
        return Err(PoolError::LaunchRefused(format!(
            "opencode: {ENV_CONFIG_CONTENT} is not a JSON object"
        )));
    };
    if let Some((bridge, endpoint)) = mcp {
        let mcp = root.entry("mcp").or_insert_with(|| json!({}));
        let Some(mcp) = mcp.as_object_mut() else {
            return Err(PoolError::LaunchRefused(format!(
                "opencode: {ENV_CONFIG_CONTENT} mcp is not an object"
            )));
        };
        mcp.insert(
            MCP_SERVER_NAME.into(),
            json!({ "type": "local", "command": bridge_command(bridge, endpoint), "enabled": true }),
        );
    }
    let tools = root.entry("tools").or_insert_with(|| json!({}));
    let Some(tools) = tools.as_object_mut() else {
        return Err(PoolError::LaunchRefused(format!(
            "opencode: {ENV_CONFIG_CONTENT} tools is not an object"
        )));
    };
    for tool in opencode_disabled_tools(role) {
        tools.insert(tool.into(), json!(false));
    }
    Ok(content.to_string())
}

const SKILL_FOLDERS: [&str; 4] = [
    ".opencode/skill",
    ".opencode/skills",
    ".claude/skills",
    ".agents/skills",
];

/// Names the instructions and the skills of `project` in Akort's settings `content`, because the project's own don't count.
/// `AGENTS.md` goes before `CLAUDE.md`, as in OpenCode; one that is missing may come later, one that leads outside is left out.
fn with_project_texts(content: &str, project: &Path) -> Result<String, PoolError> {
    let mut settings: Value = serde_json::from_str(content).map_err(|err| {
        PoolError::LaunchRefused(format!("opencode: {ENV_CONFIG_CONTENT} is not JSON: {err}"))
    })?;
    let [agents, claude] = ["AGENTS.md", "CLAUDE.md"].map(|name| project.join(name));
    let text = match claude.is_file() && !agents.is_file() {
        true => claude,
        false => agents,
    };
    let texts = leads_inside(project, &text, Path::is_file).then_some(text);
    let mut skills = SKILL_FOLDERS.map(|folder| project.join(folder)).to_vec();
    skills.retain(|folder| leads_inside(project, folder, Path::is_dir));
    settings["instructions"] = json!(Vec::from_iter(texts));
    settings["skills"] = json!({ "paths": skills });
    Ok(settings.to_string())
}

/// Whether `path` stays inside the canonical `project` once every link is followed, and is as `wanted` or not there yet.
fn leads_inside(project: &Path, path: &Path, wanted: fn(&Path) -> bool) -> bool {
    let there = path
        .ancestors()
        .find(|part| part.symlink_metadata().is_ok());
    let inside = there.is_some_and(|there| {
        let real = there.canonicalize();
        real.is_ok_and(|real| real.starts_with(project) && (there != path || wanted(&real)))
    });
    // OpenCode replaces what stands in braces in its settings, also within a path.
    let named = inside && path.to_str().is_some_and(|path| !path.contains('{'));
    if !named {
        tracing::warn!(code = "opencode_project_text_refused", path = %path.display(), "left out of an agent's instructions and skills: it leads outside the project, is not of the right kind, or has a brace in its path");
    }
    named
}

impl Default for OpenCodeConfig {
    fn default() -> Self {
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
            .unwrap_or_else(std::env::temp_dir);
        Self {
            binary: PathBuf::from("opencode"),
            state_dir: state_root.join("akort/opencode"),
            env: BTreeMap::new(),
            startup_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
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

/// The verified identity of a running host process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPid {
    pub pid: u32,
    pub start_identity: String,
}

/// Where a started host answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeListener {
    /// `127.0.0.1:port`, identified by the pid the host reports from `/api/info`; `pid` is the spawned child, stopped if it never gets ready.
    Tcp { pid: Option<HostPid> },
    /// A Unix control socket, alone in its sandbox-writable dir, in front of a sandboxed host identified by the sandbox launcher's own pid.
    Unix { control_sock: PathBuf, pid: HostPid },
}

/// One agent's host launch; `workdir` is the daemon-private instance dir and `worktree` the only workspace it sees.
pub struct AgentServe<'a> {
    pub agent_id: &'a str,
    pub instance_id: &'a str,
    pub worktree: &'a Path,
    pub workdir: &'a Path,
    pub runtime_home: &'a Path,
    pub port: u16,
    pub password: &'a str,
    pub env: &'a BTreeMap<String, String>,
    /// The agent's canonical MCP socket when the launch resolved one.
    pub mcp_endpoint: Option<&'a str>,
    /// More folders of its checkout that it may write.
    pub checkout_dirs: &'a [PathBuf],
}

/// The OS-process half of a host; the HTTP protocol stays in this module.
pub trait ServeBackend: Send + Sync + 'static {
    /// Starts a detached `opencode serve` listening on `127.0.0.1:port` that accepts `password`.
    fn start<'a>(
        &'a self,
        workdir: &'a Path,
        port: u16,
        password: &'a str,
        env: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>>;

    /// Whether every host belongs to one agent and starts through [`ServeBackend::start_for_agent`].
    fn uses_contained_launch(&self) -> bool {
        false
    }

    fn start_for_agent<'a>(
        &'a self,
        serve: &'a AgentServe<'a>,
    ) -> Io<'a, Result<ServeListener, PoolError>> {
        Box::pin(async move {
            self.start(serve.workdir, serve.port, serve.password, serve.env)
                .await
                .map(|()| ServeListener::Tcp { pid: None })
        })
    }

    /// Whether its hosts run without a sandbox and so see every file the daemon's user sees; false when that is not known.
    fn unsandboxed(&self) -> bool {
        false
    }

    /// Whether `serve`'s host will see its agent's socket folder, attachments included.
    fn shows_socket_dir(&self, _serve: &AgentServe<'_>) -> bool {
        self.unsandboxed()
    }

    /// The identity of `pid` (as the host reports it from `/api/info`) if it is running now.
    fn identify(&self, pid: u32) -> Option<HostPid>;

    fn is_alive(&self, pid: &HostPid) -> bool;

    fn liveness(&self, pid: &HostPid) -> Liveness;

    /// Ok only once the host's exit is proven.
    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>>;
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    pub const OPENCODE_COMPETING_ORCHESTRATION_TOOLS: &[&str] =
        super::OPENCODE_COMPETING_ORCHESTRATION_TOOLS;
    pub const OPENCODE_WRITE_TOOLS: &[&str] = super::OPENCODE_WRITE_TOOLS;
}
