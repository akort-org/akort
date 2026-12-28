//! `opencode serve` v2 HTTP: one reconnectable host per account (per agent when contained) multiplexing its sessions.

mod auth;
#[cfg(test)]
mod auth_tests;
mod home;
#[cfg(test)]
mod home_tests;
mod lifecycle;
mod models;
#[cfg(all(test, unix))]
mod models_tests;
mod oauth_lease;
#[cfg(test)]
mod oauth_lease_tests;
pub mod provider;

use std::collections::{BTreeMap, VecDeque};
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
use akort_providers::launch_env::{ENV_FOLDERS_MANIFEST, launch_folder_env};
use akort_providers::pool::role_is_read_only;
use akort_providers::pool::{
    CancelOutcome, HandoffReplay, LaunchSpec, NotRun, PoolError, Prepared, ReattachRefused,
    Reattached, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    StrayProcess, TerminateOutcome, ToolCallEvent, TurnAccepted, TurnAttempt, TurnObserver,
    TurnOutcome, TurnReconcile, TurnRequest, terminate_verified,
};
use akort_providers::sandbox_launch::{contained_launch_error, refuse_hidden_program};
use akort_providers::shared_host::{
    DurableBinding, HostBinding, HostInstance, HostLauncher, HostLookup, HostProof,
    SharedHostSupervisor, StartedHost, UnbindProof, terminate_detached,
};
use akort_providers::shim::{EGRESS_SOCKET_FILE, McpBridge};

const ACCEPTED_INTENTS_KEPT: usize = 256;
const BASIC_USER: &str = "opencode";
const PASSWORD_FILE: &str = "password";
const BINDINGS_FILE: &str = "bindings.json";
/// Who a host was started for and where it answers, so a reconnect can prove both.
const HOST_FILE: &str = "host.json";
pub(crate) const HOST_ISOLATION_VERSION: u32 = 2;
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

    /// The identity of `pid` (as the host reports it from `/api/info`) if it is running now.
    fn identify(&self, pid: u32) -> Option<HostPid>;

    fn is_alive(&self, pid: &HostPid) -> bool;

    fn liveness(&self, pid: &HostPid) -> Liveness;

    /// Ok only once the host's exit is proven.
    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>>;
}

/// Spawns the real `opencode` binary per agent through [`spawn_contained`].
pub struct ProcessServe {
    config: OpenCodeConfig,
    host: Arc<dyn ProcessHost>,
}

impl ProcessServe {
    pub fn new(binary: PathBuf, host: Arc<dyn ProcessHost>) -> Self {
        Self::with_config(
            OpenCodeConfig {
                binary,
                ..OpenCodeConfig::default()
            },
            host,
        )
    }

    pub fn with_config(config: OpenCodeConfig, host: Arc<dyn ProcessHost>) -> Self {
        Self { config, host }
    }

    /// The sandbox for `serve`'s host: its worktree, its control-socket dir, its MCP socket and egress when configured.
    fn sandbox(
        &self,
        serve: &AgentServe<'_>,
        programs: &[&Path],
        socket_dir: Option<&Path>,
    ) -> Result<WorkerSandboxSpec, PoolError> {
        let config = &self.config;
        let sock_dir = ensure_agent_socket_dir(config.daemon_state_dir(), serve.agent_id)
            .map_err(launch_error)?;
        let mut sandbox = WorkerSandboxSpec::new(serve.agent_id, serve.worktree, &sock_dir)
            .with_allow_uncontained_local_workers(
                config.containment.allow_uncontained_local_workers,
            )
            .with_rw_path(serve.runtime_home);
        if let Some(socket_dir) = socket_dir {
            sandbox = sandbox.with_rw_path(socket_dir);
        }
        #[cfg(unix)]
        {
            let mcp_sock = serve.mcp_endpoint.map_or_else(
                || sock_dir.join(akort_providers::agent_endpoint::MCP_SOCKET_FILE),
                PathBuf::from,
            );
            if mcp_sock.exists() {
                sandbox = sandbox.with_mcp_sock_path(&mcp_sock);
            } else if config.mcp_bridge.is_some() {
                return Err(PoolError::LaunchRefused(format!(
                    "opencode: MCP bridge configured but {} is missing",
                    mcp_sock.display()
                )));
            }
        }
        if config.egress_proxy {
            let bridge = config.bridge_path.as_ref().ok_or_else(|| {
                PoolError::LaunchRefused(
                    "opencode: egress proxy requires a bridge_path; refusing a launch without egress control"
                        .into(),
                )
            })?;
            sandbox = sandbox
                .with_network_mode(NetworkMode::EgressProxy {
                    egress_sock_path: sock_dir.join(EGRESS_SOCKET_FILE),
                })
                .with_egress_forwarder(bridge);
        }
        let mut sanitized_env = serve.env.clone();
        home::apply_isolated_env(&mut sanitized_env, serve.runtime_home);
        for (name, value) in sanitized_env {
            if name != ENV_AGENT_TOKEN && name != ENV_SERVER_PASSWORD {
                if name == ENV_FOLDERS_MANIFEST {
                    sandbox = sandbox.with_ro_state_file(&value);
                }
                sandbox = sandbox.with_extra_env(name, value);
            }
        }
        for program in programs {
            if !is_os_ro_mounted(program, config.daemon_state_dir()) {
                sandbox = sandbox.with_allowed_ro_path(*program);
            }
        }
        Ok(sandbox)
    }

    /// Spawns `serve`'s host: behind `socket_dir/control.sock` in a bwrap sandbox, or on loopback when uncontained.
    async fn launch(
        &self,
        serve: &AgentServe<'_>,
        socket_dir: Option<&Path>,
    ) -> Result<ServeListener, PoolError> {
        let config = &self.config;
        let binary = resolve_program(&config.binary)?;
        let port = serve.port.to_string();
        let serve_args = ["serve", "--hostname", "127.0.0.1", "--port", &port];
        #[cfg_attr(not(unix), allow(unused_mut))]
        let (program, args, control_sock, mut sandbox) = match socket_dir {
            Some(socket_dir) => {
                let bridge = config
                    .bridge_path
                    .clone()
                    .or_else(|| config.mcp_bridge.as_ref().map(|b| PathBuf::from(&b.command)))
                    .ok_or_else(|| {
                        PoolError::LaunchRefused(
                            "opencode contained launch requires akort-mcp-bridge for --unshare-net control channel"
                                .into(),
                        )
                    })?;
                let bridge = resolve_program(&bridge)?;
                let mut programs = vec![bridge.as_path()];
                let mcp_command = config
                    .mcp_bridge
                    .as_ref()
                    .map(|b| resolve_program(Path::new(&b.command)))
                    .transpose()?;
                programs.extend(mcp_command.as_deref());
                let control_sock = socket_dir.join(CONTROL_SOCKET_FILE);
                if control_sock.as_os_str().len() > SUN_PATH_MAX {
                    return Err(PoolError::LaunchRefused(format!(
                        "opencode: control socket {} exceeds {SUN_PATH_MAX} bytes",
                        control_sock.display()
                    )));
                }
                let sandbox = self
                    .sandbox(serve, &programs, Some(socket_dir))?
                    .with_cli_program(&binary)
                    .with_inherited_fd(password_pipe(serve.password)?);
                let mut args: Vec<std::ffi::OsString> = vec![
                    "ingress-exec".into(),
                    control_sock.clone().into(),
                    format!("127.0.0.1:{port}").into(),
                    "--".into(),
                    "/bin/sh".into(),
                    "-c".into(),
                    PASSWORD_EXEC.into(),
                    "sh".into(),
                    binary.clone().into(),
                ];
                args.extend(serve_args.iter().map(Into::into));
                (bridge, args, Some(control_sock), sandbox)
            }
            None => {
                let sandbox = self
                    .sandbox(serve, &[], None)?
                    .with_cli_program(&binary)
                    .with_extra_env(ENV_SERVER_PASSWORD, serve.password);
                let args = serve_args.iter().map(Into::into).collect();
                (binary.clone(), args, None, sandbox)
            }
        };
        #[cfg(unix)]
        if let Some(shim_binary) = config.shim_binary.as_deref() {
            let supervisor = akort_providers::shim::inherit_shim_supervisor(
                shim_binary,
                config.daemon_state_dir(),
                "opencode",
                format!("opencode:{}:{}", serve.agent_id, serve.instance_id),
            )?;
            sandbox = sandbox.with_supervisor(supervisor);
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(serve.workdir.join(SERVE_LOG_FILE))
            .map_err(|err| PoolError::Launch(format!("opening serve log: {err}")))?;
        let log_err = log
            .try_clone()
            .map_err(|err| PoolError::Launch(format!("opening serve log: {err}")))?;
        let io = SpawnIo {
            stdin: std::process::Stdio::null(),
            stdout: log.into(),
            stderr: log_err.into(),
        };
        refuse_hidden_program("opencode", &config.containment, &sandbox, &binary)?;
        let launched = spawn_contained(&config.containment, &sandbox, &program, &args, io)
            .map_err(launch_error)?
            .ready_async()
            .await
            .map_err(launch_error)?;
        let identity = launched.child.id().and_then(|pid| self.identify(pid));
        if control_sock.is_some() && identity.is_none() {
            launched.kill_process_group();
        }
        let mut child = launched.child;
        let listener = match (control_sock, identity) {
            (None, pid) => ServeListener::Tcp { pid },
            (Some(control_sock), Some(pid)) => ServeListener::Unix { control_sock, pid },
            (Some(_), None) => {
                return Err(match child.wait().await {
                    Ok(_) => PoolError::Launch(
                        "opencode: contained host has no verifiable identity".into(),
                    ),
                    Err(_) => PoolError::MayStillRun(None),
                });
            }
        };
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(listener)
    }
}

/// A pipe already holding `password` and its EOF, for the sandbox's fd 9.
#[cfg(unix)]
fn password_pipe(
    password: &str,
) -> Result<akort_daemon_containment::containment::OwnedHandle, PoolError> {
    use std::io::Write;
    let fail = |err: std::io::Error| PoolError::Launch(format!("opencode: password pipe: {err}"));
    let (read, mut write) = std::io::pipe().map_err(fail)?;
    write
        .write_all(format!("{password}\n").as_bytes())
        .map_err(fail)?;
    drop(write);
    Ok(read.into())
}

#[cfg(not(unix))]
fn password_pipe(
    _password: &str,
) -> Result<akort_daemon_containment::containment::OwnedHandle, PoolError> {
    Err(PoolError::LaunchRefused(
        "opencode: sandboxed hosts are unsupported on this platform".into(),
    ))
}

/// `program` as an absolute canonical path, searching the daemon's `PATH` for a bare name.
fn resolve_program(program: &Path) -> Result<PathBuf, PoolError> {
    let bare = program.components().count() == 1 && !program.is_absolute();
    let found = match bare {
        false => program.to_path_buf(),
        true => std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join(program))
                    .find(|candidate| candidate.is_file())
            })
            .unwrap_or_else(|| program.to_path_buf()),
    };
    std::fs::canonicalize(&found)
        .map_err(|err| launch_io_error(format!("spawning {found:?}"), &err))
}

pub(crate) fn launch_error(error: ContainmentError) -> PoolError {
    contained_launch_error("opencode", error)
}

impl ServeBackend for ProcessServe {
    fn start<'a>(
        &'a self,
        _workdir: &'a Path,
        _port: u16,
        _password: &'a str,
        _env: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async {
            Err(PoolError::LaunchRefused(
                "opencode: a contained host is only launched for one agent".into(),
            ))
        })
    }

    fn uses_contained_launch(&self) -> bool {
        true
    }

    fn start_for_agent<'a>(
        &'a self,
        serve: &'a AgentServe<'a>,
    ) -> Io<'a, Result<ServeListener, PoolError>> {
        Box::pin(async move {
            // `--unshare-net` hides the sandbox's loopback, so its port is reached through a socket in a dir of its own.
            let ingress = cfg!(target_os = "linux")
                && probe_containment_available(&self.config.containment).is_ok();
            if !ingress {
                return self.launch(serve, None).await;
            }
            let socket_dir = ensure_agent_home_dir(self.config.daemon_state_dir(), serve.agent_id)
                .map_err(launch_error)?
                .join("oc")
                .join(instance_dir_name(serve.instance_id));
            create_private_dir(&socket_dir)?;
            let launched = self.launch(serve, Some(&socket_dir)).await;
            if launched.is_err() {
                let _ = std::fs::remove_dir_all(&socket_dir);
            }
            launched
        })
    }

    fn identify(&self, pid: u32) -> Option<HostPid> {
        let start_identity = ProcfsHost::start_identity(pid)?;
        Some(HostPid {
            pid,
            start_identity,
        })
    }

    fn is_alive(&self, pid: &HostPid) -> bool {
        self.liveness(pid) == Liveness::Alive
    }

    fn liveness(&self, pid: &HostPid) -> Liveness {
        self.host.inspect(pid.pid, &pid.start_identity)
    }

    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let host_process = SessionLaunch {
                pid: Some(pid.pid),
                start_identity: Some(pid.start_identity.clone()),
                external_session_id: String::new(),
                control_channel_uri: None,
                session_bind_token: String::new(),
                process_group_token: None,
            };
            if terminate_verified(self.host.as_ref(), &host_process)?
                == TerminateOutcome::NotRunning
            {
                return Ok(());
            }
            let proof = HostProof {
                host: self.host.clone(),
                pid: pid.pid,
                start_identity: pid.start_identity.clone(),
                grace: STOP_GRACE,
            };
            match proof.exited().await {
                true => Ok(()),
                false => Err(PoolError::Unverified(format!(
                    "opencode: serve pid {} did not exit after SIGTERM",
                    pid.pid
                ))),
            }
        })
    }
}

type HttpClient = Client<HttpConnector, Full<Bytes>>;

fn new_client() -> HttpClient {
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .build(HttpConnector::new())
}

/// ENOENT/EACCES cannot be fixed by retrying, so they refuse the launch; other I/O errors are transient.
fn launch_io_error(what: String, err: &std::io::Error) -> PoolError {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    let detail = format!("opencode: {what}: {err}");
    match err.kind() {
        NotFound | PermissionDenied => PoolError::LaunchRefused(detail),
        _ => PoolError::Launch(detail),
    }
}

/// Where akortd reaches one host.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Endpoint {
    /// `http://127.0.0.1:{port}`.
    Tcp(String),
    /// The `control.sock` in a contained host's instance dir.
    Unix(PathBuf),
}

impl Endpoint {
    fn uri(&self, instance_id: &str) -> String {
        match self {
            Self::Tcp(base) => format!("{base}#{instance_id}"),
            Self::Unix(sock) => format!("unix://{}#{instance_id}", sock.display()),
        }
    }
}

/// A contained instance's directory name, short so its `control.sock` fits `sun_path`.
fn instance_dir_name(instance_id: &str) -> String {
    digest_hex(&[instance_id])[..12].to_owned()
}

/// `http://127.0.0.1:{port}#{instance_id}` or `unix://{…/oc/<dir>/control.sock}#{instance_id}` split into its endpoint and instance id.
fn parse_host_uri(uri: &str) -> Option<(Endpoint, String)> {
    let (base, instance) = uri.rsplit_once('#')?;
    let valid_instance = !instance.is_empty()
        && instance
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid_instance {
        return None;
    }
    if let Some(sock) = base.strip_prefix("unix://") {
        let sock = Path::new(sock);
        let dir = sock.parent()?;
        let valid = sock.is_absolute()
            && sock.components().all(|c| {
                matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
            && sock.file_name()? == CONTROL_SOCKET_FILE
            && dir.file_name()? == instance_dir_name(instance).as_str()
            && dir.parent()?.file_name()? == "oc";
        return valid.then(|| (Endpoint::Unix(sock.to_path_buf()), instance.to_owned()));
    }
    let parsed: Uri = base.parse().ok()?;
    let valid = parsed.scheme_str() == Some("http")
        && parsed.host() == Some("127.0.0.1")
        && parsed.port_u16().is_some();
    valid.then(|| {
        (
            Endpoint::Tcp(base.trim_end_matches('/').to_owned()),
            instance.to_owned(),
        )
    })
}

fn digest_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex::encode(&hasher.finalize()[..16])
}

/// The session id a binding's first launch creates, so a retried create is idempotent host-side.
fn session_id_for(binding: &SessionBinding) -> String {
    format!("ses_akort_{}", digest_hex(&[&binding.session_bind_token]))
}

/// The prompt id for `intent_key` in a session; opencode dedupes on it, so retries never replay input.
fn message_id_for(external_session_id: &str, intent_key: &str) -> String {
    format!(
        "msg_akort_{}",
        digest_hex(&[external_session_id, intent_key])
    )
}

fn session_title(agent_id: &str, binding: &SessionBinding) -> String {
    format!("akort {agent_id} {}", binding.session_bind_token)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredBinding {
    resume_attempt_id: String,
    session_gen: i64,
    session_bind_token: String,
    control_channel_uri: Option<String>,
    /// Kept after an exact unbind as durable proof the binding was dropped.
    #[serde(default)]
    unbound: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_session_id: Option<String>,
}

impl From<&SessionBinding> for StoredBinding {
    fn from(binding: &SessionBinding) -> Self {
        Self {
            resume_attempt_id: binding.resume_attempt_id.clone(),
            session_gen: binding.session_gen,
            session_bind_token: binding.session_bind_token.clone(),
            control_channel_uri: binding.control_channel_uri.clone(),
            unbound: false,
            external_session_id: None,
        }
    }
}

impl From<StoredBinding> for SessionBinding {
    fn from(stored: StoredBinding) -> Self {
        Self {
            resume_attempt_id: stored.resume_attempt_id,
            session_gen: stored.session_gen,
            session_bind_token: stored.session_bind_token,
            control_channel_uri: stored.control_channel_uri,
        }
    }
}

fn akort_tag(agent_id: &str, binding: &SessionBinding) -> Value {
    json!({
        "agent_id": agent_id,
        "resume_attempt_id": binding.resume_attempt_id,
        "session_gen": binding.session_gen,
        "session_bind_token": binding.session_bind_token,
    })
}

fn tag_matches(session: &Value, binding: &SessionBinding) -> bool {
    let tag = &session["metadata"]["akort"];
    tag["session_bind_token"] == binding.session_bind_token.as_str()
        && tag["session_gen"] == binding.session_gen
        && tag["resume_attempt_id"] == binding.resume_attempt_id.as_str()
}

/// An authenticated connection to one host instance.
pub struct OpenCodeHost {
    endpoint: Endpoint,
    authorization: HeaderValue,
    dir: PathBuf,
    pid: HostPid,
    client: HttpClient,
    timeout: Duration,
    /// A contained host sees only this workspace; `None` for a shared host.
    worktree: Option<PathBuf>,
    /// The sandbox-writable dir holding only `control.sock`, removed with the host.
    socket_dir: Option<PathBuf>,
    /// Shared-backend runtime home stored outside `dir`, removed when the host stops.
    shared_runtime_home: Option<PathBuf>,
    /// Active single-owner OAuth refresh lease synced back and released on host stop.
    oauth_lease: Option<oauth_lease::OAuthLease>,
}

/// What the daemon-private instance dir records about a host, so a reconnect can prove whose it is and where it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HostRecord {
    control_channel_uri: String,
    account_key: String,
    /// The one agent a per-agent host serves; `None` for an account-shared host.
    agent_id: Option<String>,
    worktree: Option<PathBuf>,
    /// The sandbox launcher behind a control socket, since the sandboxed host reports a namespace-local pid.
    launcher: Option<HostPid>,
    #[serde(default)]
    isolation_version: u32,
    #[serde(default)]
    runtime_home: Option<PathBuf>,
    #[serde(default)]
    account_home: Option<PathBuf>,
}

/// Where a prompt sits on the host: in history (`Delivered`), waiting in the inbox, or unknown to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageState {
    Delivered { created_ms: Option<u64> },
    Queued,
    Absent,
}

/// An execution's end as the host recorded it in the session's messages.
#[derive(Debug, Clone)]
struct IdleMarker {
    created_ms: u64,
    outcome: TurnOutcome,
    signal: Option<ProviderSignal>,
}

/// What the host proves about one prompt's turn.
#[derive(Debug, Clone)]
enum PromptState {
    Absent,
    Queued,
    /// Delivered with no idle marker after it, so it belongs to the host's open turn; `active` is whether an execution is running.
    Open {
        active: bool,
    },
    Closed(IdleMarker),
}

const IDLE_MARKER_PAGES: usize = 64;

/// Reads of a reattached prompt's state taken, all while it is still speculative, before it is promoted.
const ADOPTION_PROBES: usize = 3;

/// A millisecond timestamp the host sent as a JSON number.
fn millis(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().filter(|ms| *ms >= 0.0).map(|ms| ms as u64))
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The outcome and provider evidence of a failed execution's `error`.
fn failure(error: &Value) -> (TurnOutcome, Option<ProviderSignal>) {
    let message = error["message"]
        .as_str()
        .map_or_else(|| error.to_string(), str::to_owned);
    (TurnOutcome::Failed(message), failure_signal(error))
}

pub(crate) struct HttpReply {
    pub(crate) status: StatusCode,
    pub(crate) body: Bytes,
}

impl HttpReply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn ok(self, what: &str) -> Result<Value, PoolError> {
        self.classified(what, PoolError::Launch)
    }

    /// Like [`Self::ok`] for session launch RPCs, where a 4xx is a permanent launch refusal the thread quotes, so without its body.
    fn launch_ok(self, what: &str) -> Result<Value, PoolError> {
        let answered = format!("{what}: HTTP {}", self.status);
        self.classified(what, PoolError::LaunchRefused)
            .map_err(|error| match error {
                PoolError::LaunchRefused(_) => PoolError::LaunchRefused(answered),
                error => error,
            })
    }

    /// Like [`Self::ok`] for turn-time RPCs, where a 4xx is a permanent turn rejection.
    fn turn_ok(self, what: &str) -> Result<Value, PoolError> {
        self.classified(what, PoolError::TurnRejected)
    }

    fn classified(
        self,
        what: &str,
        client_error: fn(String) -> PoolError,
    ) -> Result<Value, PoolError> {
        if self.status.is_success() {
            return Ok(self.json());
        }
        let snippet: String = String::from_utf8_lossy(&self.body)
            .chars()
            .take(300)
            .collect();
        let detail = format!("{what}: HTTP {}: {snippet}", self.status);
        let retryable = self.status.is_server_error()
            || matches!(
                self.status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
            );
        Err(if retryable {
            PoolError::Launch(detail)
        } else {
            client_error(detail)
        })
    }
}

fn authorization(password: &str) -> Result<HeaderValue, PoolError> {
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("{BASIC_USER}:{password}"));
    let mut value = HeaderValue::from_str(&format!("Basic {encoded}"))
        .map_err(|_| PoolError::Launch("host password is not a valid header value".into()))?;
    value.set_sensitive(true);
    Ok(value)
}

impl OpenCodeHost {
    pub(crate) fn for_endpoint(
        endpoint: Endpoint,
        dir: PathBuf,
        password: &str,
        timeout: Duration,
    ) -> Result<Self, PoolError> {
        Ok(Self {
            endpoint,
            authorization: authorization(password)?,
            dir,
            pid: HostPid {
                pid: 0,
                start_identity: String::new(),
            },
            client: new_client(),
            timeout,
            worktree: None,
            socket_dir: None,
            shared_runtime_home: None,
            oauth_lease: None,
        })
    }

    fn request_builder(&self, method: Method, path: &str) -> http::request::Builder {
        let builder = match &self.endpoint {
            Endpoint::Tcp(base) => Request::builder().uri(format!("{base}{path}")),
            Endpoint::Unix(_) => Request::builder().uri(path).header(HOST, "localhost"),
        };
        builder
            .method(method)
            .header(AUTHORIZATION, self.authorization.clone())
    }

    /// One HTTP/1.1 exchange; over the control socket each request takes its own connection.
    async fn send(
        &self,
        request: Request<Full<Bytes>>,
    ) -> Result<http::Response<Incoming>, String> {
        match &self.endpoint {
            Endpoint::Tcp(_) => self
                .client
                .request(request)
                .await
                .map_err(|err| err.to_string()),
            #[cfg(unix)]
            Endpoint::Unix(sock) => {
                let stream = tokio::net::UnixStream::connect(sock)
                    .await
                    .map_err(|err| format!("connecting {}: {err}", sock.display()))?;
                let (mut sender, connection) =
                    hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                        .await
                        .map_err(|err| err.to_string())?;
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                sender
                    .send_request(request)
                    .await
                    .map_err(|err| err.to_string())
            }
            #[cfg(not(unix))]
            Endpoint::Unix(_) => {
                Err("Unix control sockets are unsupported on this platform".into())
            }
        }
    }

    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<HttpReply, PoolError> {
        let bytes = match body {
            Some(body) => Bytes::from(
                serde_json::to_vec(body)
                    .map_err(|err| PoolError::Launch(format!("encoding request: {err}")))?,
            ),
            None => Bytes::new(),
        };
        let request = self
            .request_builder(method, path)
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(bytes))
            .map_err(|err| PoolError::Launch(format!("building request: {err}")))?;
        let exchange = async {
            let response = self
                .send(request)
                .await
                .map_err(|err| PoolError::Launch(format!("request failed: {err}")))?;
            let status = response.status();
            let body = http_body_util::Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|err| PoolError::Launch(format!("reading response: {err}")))?
                .to_bytes();
            Ok(HttpReply { status, body })
        };
        let timeout = self.timeout;
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| PoolError::Launch(format!("no response within {timeout:?}")))?
    }

    /// Registers the agent's `akort` MCP server for sessions in `directory`.
    async fn register_mcp(&self, directory: &str, server: &Value) -> Result<(), PoolError> {
        let path = format!(
            "/api/experimental/mcp/{MCP_SERVER_NAME}?location={}",
            query_escape(directory)
        );
        self.call(Method::PUT, &path, Some(server))
            .await?
            .launch_ok("register akort MCP server")?;
        Ok(())
    }

    /// Refuses a session directory a contained host cannot see.
    fn admits(&self, directory: &str) -> Result<(), PoolError> {
        let Some(worktree) = &self.worktree else {
            return Ok(());
        };
        let canonical = std::fs::canonicalize(directory).map_err(|err| {
            PoolError::LaunchRefused(format!("opencode session directory {directory}: {err}"))
        })?;
        match canonical.starts_with(worktree) {
            true => Ok(()),
            false => Err(PoolError::LaunchRefused(format!(
                "opencode: session directory {directory} is outside the agent host's worktree {}",
                worktree.display()
            ))),
        }
    }

    async fn info_pid(&self) -> Result<u32, PoolError> {
        let info = self
            .call(Method::GET, "/api/info", None)
            .await?
            .ok("info")?;
        info["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .ok_or_else(|| PoolError::Launch("host info has no pid".into()))
    }

    async fn session(&self, session_id: &str) -> Result<Option<Value>, PoolError> {
        let reply = self
            .call(Method::GET, &format!("/api/session/{session_id}"), None)
            .await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(reply.ok("get session")?["data"].take()))
    }

    /// Whether the host holds the prompt `message_id`, delivered or still queued in the inbox.
    async fn holds_message(&self, session_id: &str, message_id: &str) -> Result<bool, PoolError> {
        let state = self.message_state(session_id, message_id).await?;
        Ok(state != MessageState::Absent)
    }

    /// Where the prompt sits; `Absent` only when history, inbox and history again all miss, since delivery moves a prompt from the inbox to history.
    async fn message_state(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<MessageState, PoolError> {
        let delivered = self.history_state(session_id, message_id).await?;
        if delivered != MessageState::Absent {
            return Ok(delivered);
        }
        let inbox = self
            .call(
                Method::GET,
                &format!("/api/session/{session_id}/inbox"),
                None,
            )
            .await?
            .turn_ok("get inbox")?;
        let items = inbox["data"]
            .as_array()
            .ok_or_else(|| PoolError::Launch("host inbox is not a list".into()))?;
        let mut queued = false;
        for item in items {
            let id = item["id"]
                .as_str()
                .ok_or_else(|| PoolError::Launch("host inbox item has no id".into()))?;
            queued |= id == message_id;
        }
        if queued {
            return Ok(MessageState::Queued);
        }
        self.history_state(session_id, message_id).await
    }

    async fn history_state(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<MessageState, PoolError> {
        let reply = self
            .call(
                Method::GET,
                &format!("/api/session/{session_id}/message/{message_id}"),
                None,
            )
            .await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(MessageState::Absent);
        }
        let message = reply.turn_ok("get message")?;
        let data = &message["data"];
        if data["id"] != message_id {
            return Err(PoolError::Launch(
                "host answered for another message".into(),
            ));
        }
        Ok(MessageState::Delivered {
            created_ms: millis(&data["time"]["created"]),
        })
    }

    /// Every idle marker of the session: the host writes one when an execution ends, and a prompt belongs to the turn that the first marker after it closes.
    async fn idle_markers(&self, session_id: &str) -> Result<Vec<IdleMarker>, PoolError> {
        let malformed = |what: &str| PoolError::Launch(format!("host idle marker {what}"));
        let mut markers = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..IDLE_MARKER_PAGES {
            let mut path = format!("/api/session/{session_id}/message?type=idle");
            if let Some(cursor) = &cursor {
                path.push_str("&cursor=");
                path.push_str(&query_escape(cursor));
            }
            let page = self
                .call(Method::GET, &path, None)
                .await?
                .ok("list idle markers")?;
            let items = page["data"]
                .as_array()
                .ok_or_else(|| PoolError::Launch("host message list is not a list".into()))?;
            for item in items.iter().filter(|item| item["type"] == "idle") {
                let created_ms = millis(&item["time"]["created"])
                    .ok_or_else(|| malformed("has no creation time"))?;
                let (outcome, signal) = match item["outcome"].as_str() {
                    Some("succeeded") => (TurnOutcome::Completed, None),
                    Some("interrupted") => (TurnOutcome::Cancelled, None),
                    Some("failed") => failure(&item["error"]),
                    _ => return Err(malformed("has no known outcome")),
                };
                markers.push(IdleMarker {
                    created_ms,
                    outcome,
                    signal,
                });
            }
            match &page["cursor"]["next"] {
                Value::Null => return Ok(markers),
                Value::String(next) => cursor = Some(next.clone()),
                _ => return Err(malformed("page cursor is not a string")),
            }
        }
        Err(PoolError::Launch(
            "host has more idle markers than akort reads".into(),
        ))
    }

    /// What the host proves about one prompt: queued, running as part of the open turn, or closed by an idle marker after it.
    async fn prompt_state(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<PromptState, PoolError> {
        let created_ms = match self.message_state(session_id, message_id).await? {
            MessageState::Absent => return Ok(PromptState::Absent),
            MessageState::Queued => return Ok(PromptState::Queued),
            MessageState::Delivered { created_ms } => created_ms
                .ok_or_else(|| PoolError::Launch("host message has no creation time".into()))?,
        };
        let closing = self
            .idle_markers(session_id)
            .await?
            .into_iter()
            .filter(|marker| marker.created_ms > created_ms)
            .min_by_key(|marker| marker.created_ms);
        match closing {
            Some(marker) => Ok(PromptState::Closed(marker)),
            None => Ok(PromptState::Open {
                active: self.session_active(session_id).await?,
            }),
        }
    }

    /// Whether the host's agent is running `session_id` right now; a session it omits is idle.
    async fn session_active(&self, session_id: &str) -> Result<bool, PoolError> {
        let active = self
            .call(Method::GET, "/api/session/active", None)
            .await?
            .ok("active sessions")?;
        active["data"]
            .as_object()
            .map(|sessions| sessions.contains_key(session_id))
            .ok_or_else(|| PoolError::Launch("host active-session list is not an object".into()))
    }

    fn read_bindings(&self) -> Result<Vec<StoredBinding>, PoolError> {
        read_bindings_in_dir(&self.dir)
    }

    fn write_bindings(&self, bindings: &[StoredBinding]) -> Result<(), PoolError> {
        let bytes = serde_json::to_vec(bindings)
            .map_err(|err| PoolError::Launch(format!("encoding bindings: {err}")))?;
        write_durably(&self.dir, BINDINGS_FILE, &bytes)
    }
}

fn read_bindings_in_dir(dir: &Path) -> Result<Vec<StoredBinding>, PoolError> {
    match std::fs::read(dir.join(BINDINGS_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| PoolError::Launch(format!("corrupt binding sidecar: {err}"))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(PoolError::Launch(format!("reading binding sidecar: {err}"))),
    }
}

/// Writes `name` in `dir` atomically through an exclusive, no-follow temp file.
fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), PoolError> {
    akort_daemon_kernel::ipc::write_private_file(dir, name, bytes)
        .map(drop)
        .map_err(|err| PoolError::Launch(format!("writing {name}: {err}")))
}

/// A free loopback port; never the egress forwarder's, which a sandbox's private netns already binds.
fn free_port() -> Result<u16, PoolError> {
    for _ in 0..FREE_PORT_ATTEMPTS {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .map(|addr| addr.port())
            .map_err(|err| PoolError::Launch(format!("finding a free port: {err}")))?;
        if port != akort_daemon_containment::containment::EGRESS_FORWARDER_PORT {
            return Ok(port);
        }
    }
    Err(PoolError::Launch(
        "finding a free port: only the egress forwarder's was offered".into(),
    ))
}

pub(crate) fn create_private_dir(dir: &Path) -> Result<(), PoolError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .map_err(|err| launch_io_error(format!("creating {dir:?}"), &err))
}

/// The agent a contained host starts for, staged by the adapter before each `ensure` of its slot.
#[derive(Debug, Clone)]
struct AgentHost {
    account_key: String,
    agent_id: String,
    /// Canonical; the only workspace the sandbox mounts.
    worktree: PathBuf,
    runtime_home: PathBuf,
    account_home: Option<PathBuf>,
    /// The agent's canonical MCP socket; always set when an MCP bridge is configured, which points `mcp.akort` at it.
    mcp_endpoint: Option<String>,
    role: Option<CanonicalRole>,
    folder_env: BTreeMap<String, String>,
}

/// Starts, reconnects and tracks bindings for `opencode serve` hosts.
pub struct OpenCodeLauncher {
    config: OpenCodeConfig,
    backend: Arc<dyn ServeBackend>,
    client: HttpClient,
    /// Serialises sidecar read-modify-writes, since detached unbinds bypass the supervisor's slot lock.
    sidecar: Mutex<()>,
    /// The agent each contained host slot starts for, by slot key.
    staged: Mutex<BTreeMap<String, AgentHost>>,
    oauth_leases: oauth_lease::OAuthLeaseTable,
}

impl OpenCodeLauncher {
    fn new(config: OpenCodeConfig, backend: Arc<dyn ServeBackend>) -> Self {
        let oauth_leases = oauth_lease::OAuthLeaseTable::new(&config.state_dir);
        Self {
            config,
            backend,
            client: new_client(),
            sidecar: Mutex::new(()),
            staged: Mutex::new(BTreeMap::new()),
            oauth_leases,
        }
    }

    fn has_active_bindings(&self, dir: &Path) -> Result<bool, PoolError> {
        let _sidecar = self.sidecar.lock();
        Ok(read_bindings_in_dir(dir)?.iter().any(|b| !b.unbound))
    }

    fn has_matching_binding(
        &self,
        dir: &Path,
        uri: &str,
        launch: &SessionLaunch,
    ) -> Result<bool, PoolError> {
        let _sidecar = self.sidecar.lock();
        Ok(read_bindings_in_dir(dir)?
            .iter()
            .any(|b| binding_matches_launch(b, uri, launch)))
    }

    fn mark_binding_unbound_in_dir(
        &self,
        dir: &Path,
        uri: &str,
        launch: &SessionLaunch,
    ) -> Result<Option<bool>, PoolError> {
        let _sidecar = self.sidecar.lock();
        let mut bindings = read_bindings_in_dir(dir)?;
        let Some(idx) = bindings
            .iter()
            .position(|b| binding_matches_launch(b, uri, launch))
        else {
            return Ok(None);
        };
        if !bindings[idx].unbound {
            bindings[idx].unbound = true;
            let bytes = serde_json::to_vec(&bindings)
                .map_err(|err| PoolError::Launch(format!("encoding bindings: {err}")))?;
            write_durably(dir, BINDINGS_FILE, &bytes)?;
        }
        Ok(Some(bindings.iter().any(|b| !b.unbound)))
    }

    fn acquire_oauth_lease(
        &self,
        slot_key: &str,
        instance_id: &str,
        account_home: Option<&Path>,
        runtime_home: &Path,
    ) -> Result<Option<oauth_lease::OAuthLease>, PoolError> {
        let Some(acct_home) = account_home else {
            return Ok(None);
        };
        let Some(bytes) = home::read_account_auth_bytes(acct_home)? else {
            return Ok(None);
        };
        if !oauth_lease::auth_has_oauth(&bytes) {
            return Ok(None);
        }
        self.oauth_leases
            .acquire(
                self.backend.as_ref(),
                slot_key,
                instance_id,
                acct_home,
                runtime_home,
            )
            .map(Some)
    }

    fn host(
        &self,
        endpoint: Endpoint,
        dir: PathBuf,
        password: &str,
    ) -> Result<OpenCodeHost, PoolError> {
        Ok(OpenCodeHost {
            endpoint,
            authorization: authorization(password)?,
            dir,
            pid: HostPid {
                pid: 0,
                start_identity: String::new(),
            },
            client: self.client.clone(),
            timeout: self.config.request_timeout,
            worktree: None,
            socket_dir: None,
            shared_runtime_home: None,
            oauth_lease: None,
        })
    }

    async fn identify(&self, host: &mut OpenCodeHost) -> Result<(), PoolError> {
        let pid = host.info_pid().await?;
        if let Endpoint::Unix(_) = host.endpoint {
            // A sandbox reports its namespace-local pid, so the launcher pid recorded at spawn is the identity.
            return match self.backend.is_alive(&host.pid) {
                true => Ok(()),
                false => Err(PoolError::Launch(format!(
                    "contained host pid {} is not running",
                    host.pid.pid
                ))),
            };
        }
        host.pid = self
            .backend
            .identify(pid)
            .ok_or_else(|| PoolError::Launch(format!("host pid {pid} is not running")))?;
        Ok(())
    }

    /// Waits for the new host to answer `/api/info`, backing off between connection attempts. A host that only seems
    /// gone is `NeverRan` too, so the caller must prove its exit before it passes that on.
    async fn await_ready(&self, host: &mut OpenCodeHost) -> Result<(), PoolError> {
        let deadline = Instant::now() + self.config.startup_timeout;
        let mut backoff = Duration::from_millis(25);
        loop {
            if matches!(host.endpoint, Endpoint::Unix(_)) && !self.backend.is_alive(&host.pid) {
                return Err(PoolError::NeverRan(NotRun::NotReady("opencode")));
            }
            match self.identify(host).await {
                Ok(()) => return Ok(()),
                Err(err) if Instant::now() >= deadline => {
                    return Err(PoolError::Launch(format!(
                        "opencode serve not ready within {:?}: {err}",
                        self.config.startup_timeout
                    )));
                }
                Err(_) => {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_millis(500));
                }
            }
        }
    }

    /// A fresh daemon-private instance dir holding the host's password; never mounted into any sandbox.
    fn new_instance(&self, instance_id: &str) -> Result<(PathBuf, String), PoolError> {
        let dir = self.config.state_dir.join(instance_id);
        create_private_dir(&dir)?;
        let password = hex::encode(rand::random::<[u8; 32]>());
        if let Err(err) = write_durably(&dir, PASSWORD_FILE, password.as_bytes()) {
            remove_instance(&dir, None, None);
            return Err(err);
        }
        Ok((dir, password))
    }

    async fn start_shared(
        &self,
        account_key: &str,
        instance_id: &str,
    ) -> Result<StartedHost<Arc<OpenCodeHost>>, PoolError> {
        let (dir, password) = self.new_instance(instance_id)?;
        let mut shared_cleanup = None;
        let mut pending_lease: Option<oauth_lease::OAuthLease> = None;
        let started = async {
            let daemon_state_dir = self.config.daemon_state_dir();
            let account_home = home::resolve_account_home(daemon_state_dir, account_key, &[])?;
            if account_home.is_none() {
                tracing::warn!(
                    code = "opencode_account_home_missing",
                    account_key = %account_key,
                    "no registered local opencode account home; launching shared host with empty XDG runtime home"
                );
            }
            let (runtime_home, external_cleanup) = home::prepare_shared_runtime_home(
                self.config.daemon_state_dir.as_deref(),
                &dir,
                instance_id,
            )?;
            shared_cleanup = external_cleanup.clone();
            pending_lease = self.acquire_oauth_lease(
                account_key,
                instance_id,
                account_home.as_deref(),
                &runtime_home,
            )?;
            home::seed_runtime_credentials(account_home.as_deref(), &runtime_home)?;
            let port = free_port()?;
            let endpoint = Endpoint::Tcp(format!("http://127.0.0.1:{port}"));
            let control_channel_uri = endpoint.uri(instance_id);
            let mut host = self.host(endpoint, dir.clone(), &password)?;
            host.shared_runtime_home = external_cleanup;
            write_record(
                &dir,
                &HostRecord {
                    control_channel_uri: control_channel_uri.clone(),
                    account_key: account_key.to_owned(),
                    agent_id: None,
                    worktree: None,
                    launcher: None,
                    isolation_version: HOST_ISOLATION_VERSION,
                    runtime_home: Some(runtime_home.clone()),
                    account_home,
                },
            )?;
            let mut env = self.config.env.clone();
            home::apply_isolated_env(&mut env, &runtime_home);
            let base = env.get(ENV_CONFIG_CONTENT).map(String::as_str);
            let content = config_content_with_policy(base, None, None)?;
            env.insert(ENV_CONFIG_CONTENT.into(), content);
            self.backend.start(&dir, port, &password, &env).await?;
            self.await_ready(&mut host).await?;
            if let Some(lease) = &pending_lease {
                self.oauth_leases.bind_pid(lease, &host.pid)?;
            }
            host.oauth_lease = pending_lease.take();
            Ok(StartedHost {
                handle: Arc::new(host),
                control_channel_uri,
            })
        };
        let started = started.await;
        if started.is_err() {
            if let Some(lease) = pending_lease.as_ref() {
                self.oauth_leases.abort_lease(lease);
            }
            remove_instance(&dir, None, shared_cleanup.as_deref());
        }
        started
    }

    /// One agent's host in its own sandbox; only its per-agent runtime home and socket dir are mounted into it.
    async fn start_contained(
        &self,
        agent: &AgentHost,
        instance_id: &str,
    ) -> Result<StartedHost<Arc<OpenCodeHost>>, PoolError> {
        let (dir, password) = self.new_instance(instance_id)?;
        let slot_key = format!("{}\u{0}{}", agent.account_key, agent.agent_id);
        let mut pending_lease: Option<oauth_lease::OAuthLease> = None;
        let staged = async {
            pending_lease = self.acquire_oauth_lease(
                &slot_key,
                instance_id,
                agent.account_home.as_deref(),
                &agent.runtime_home,
            )?;
            home::seed_runtime_credentials(agent.account_home.as_deref(), &agent.runtime_home)?;
            let port = free_port()?;
            let mut env = self.config.env.clone();
            env.extend(agent.folder_env.iter().map(|(k, v)| (k.clone(), v.clone())));
            home::apply_isolated_env(&mut env, &agent.runtime_home);
            let mcp = self
                .config
                .mcp_bridge
                .as_ref()
                .zip(agent.mcp_endpoint.as_deref());
            let base = env.get(ENV_CONFIG_CONTENT).map(String::as_str);
            let content = config_content_with_policy(base, mcp, agent.role)?;
            env.insert(ENV_CONFIG_CONTENT.into(), content);
            let serve = AgentServe {
                agent_id: &agent.agent_id,
                instance_id,
                worktree: &agent.worktree,
                workdir: &dir,
                runtime_home: &agent.runtime_home,
                port,
                password: &password,
                env: &env,
                mcp_endpoint: agent.mcp_endpoint.as_deref(),
            };
            let listener = self.backend.start_for_agent(&serve).await?;
            Ok::<_, PoolError>((port, listener))
        };
        let (port, listener) = match staged.await {
            Ok(staged) => staged,
            Err(err) => {
                if let Some(lease) = pending_lease.as_ref() {
                    self.oauth_leases.abort_lease(lease);
                }
                remove_instance(&dir, None, None);
                return Err(err);
            }
        };
        let mut host = self.host(
            Endpoint::Tcp(format!("http://127.0.0.1:{port}")),
            dir.clone(),
            &password,
        )?;
        host.worktree = Some(agent.worktree.clone());
        let spawned = match listener {
            ServeListener::Tcp { pid } => pid,
            ServeListener::Unix { control_sock, pid } => {
                host.socket_dir = control_sock.parent().map(Path::to_path_buf);
                host.endpoint = Endpoint::Unix(control_sock);
                host.pid = pid.clone();
                Some(pid)
            }
        };
        let control_channel_uri = host.endpoint.uri(instance_id);
        let ready = async {
            if let (Some(lease), Some(pid)) = (&pending_lease, &spawned) {
                self.oauth_leases.bind_pid(lease, pid)?;
            }
            let record = HostRecord {
                control_channel_uri: control_channel_uri.clone(),
                account_key: agent.account_key.clone(),
                agent_id: Some(agent.agent_id.clone()),
                worktree: Some(agent.worktree.clone()),
                launcher: matches!(host.endpoint, Endpoint::Unix(_)).then(|| host.pid.clone()),
                isolation_version: HOST_ISOLATION_VERSION,
                runtime_home: Some(agent.runtime_home.clone()),
                account_home: agent.account_home.clone(),
            };
            write_record(&dir, &record)?;
            self.await_ready(&mut host).await?;
            if let Some(lease) = &pending_lease {
                self.oauth_leases.bind_pid(lease, &host.pid)?;
            }
            Ok::<_, PoolError>(())
        };
        if let Err(err) = ready.await {
            let stopped = match &spawned {
                Some(pid) => self.backend.stop(pid).await,
                None => Err(PoolError::Unverified(
                    "opencode: host has no identity".into(),
                )),
            };
            if let Err(stop) = stopped {
                tracing::warn!(%stop, "an opencode host that never got ready may still run");
                return Err(PoolError::MayStillRun(spawned.map(|pid| StrayProcess {
                    pid: pid.pid,
                    start_identity: pid.start_identity,
                })));
            }
            if let Some(lease) = pending_lease.as_ref() {
                self.oauth_leases.abort_lease(lease);
            }
            remove_instance(&dir, host.socket_dir.as_deref(), None);
            return Err(err);
        }
        host.oauth_lease = pending_lease;
        Ok(StartedHost {
            handle: Arc::new(host),
            control_channel_uri,
        })
    }

    fn record_matches_owner(
        record: &HostRecord,
        uri: &str,
        account_key: &str,
        agent_id: Option<&str>,
    ) -> bool {
        record.control_channel_uri == uri
            && record.account_key == account_key
            && record.agent_id.as_deref() == agent_id
            && record.isolation_version == HOST_ISOLATION_VERSION
            && record.runtime_home.is_some()
    }

    /// Whether `uri` names a host this daemon started for exactly this account and, per-agent, this agent.
    fn owned_by(&self, uri: &str, account_key: &str, agent_id: Option<&str>) -> bool {
        let Some((_, instance_id)) = parse_host_uri(uri) else {
            return false;
        };
        read_record(&self.config.state_dir.join(instance_id))
            .is_ok_and(|record| Self::record_matches_owner(&record, uri, account_key, agent_id))
    }

    fn verify_reattach_homes(&self, uri: &str, key: &SessionKey) -> Result<(), ReattachRefused> {
        let (_, instance_id) = parse_host_uri(uri).ok_or(ReattachRefused::Mismatch)?;
        let record = read_record(&self.config.state_dir.join(instance_id))
            .map_err(|_| ReattachRefused::Mismatch)?;
        let dsd = self.config.daemon_state_dir();
        if self.backend.uses_contained_launch() {
            let expected_runtime_home =
                home::expected_agent_runtime_home(dsd, &key.agent_id, &key.account_key)
                    .map_err(|_| ReattachRefused::Mismatch)?;
            let expected_account_home = home::resolve_account_home(dsd, &key.account_key, &[])
                .map_err(|_| ReattachRefused::Mismatch)?;
            if record.runtime_home.as_deref() != Some(expected_runtime_home.as_path())
                || record.account_home != expected_account_home
            {
                return Err(ReattachRefused::Mismatch);
            }
        } else {
            let expected_account_home = home::resolve_account_home(dsd, &key.account_key, &[])
                .map_err(|_| ReattachRefused::Mismatch)?;
            if record.account_home != expected_account_home {
                return Err(ReattachRefused::Mismatch);
            }
        }
        Ok(())
    }
}

fn write_record(dir: &Path, record: &HostRecord) -> Result<(), PoolError> {
    let bytes = serde_json::to_vec(record)
        .map_err(|err| PoolError::Launch(format!("encoding host record: {err}")))?;
    write_durably(dir, HOST_FILE, &bytes)
}

fn read_record(dir: &Path) -> Result<HostRecord, PoolError> {
    std::fs::read(dir.join(HOST_FILE))
        .map_err(|err| err.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|err| err.to_string()))
        .map_err(|err| PoolError::Launch(format!("no host record in {}: {err}", dir.display())))
}

/// Removes a host's private instance dir, control-socket dir, and any external shared runtime home.
fn remove_instance(
    dir: &Path,
    socket_dir: Option<&Path>,
    shared_runtime_home: Option<&Path>,
) -> Option<std::io::Error> {
    std::iter::once(dir)
        .chain(socket_dir)
        .chain(shared_runtime_home)
        .filter_map(|dir| std::fs::remove_dir_all(dir).err())
        .find(|err| err.kind() != std::io::ErrorKind::NotFound)
}

fn cleanup_host_instance(
    dir: &Path,
    socket_dir: Option<&Path>,
    shared_runtime_home: Option<&Path>,
    preserve_runtime_home: Option<&Path>,
) -> Option<std::io::Error> {
    let keep_dir = preserve_runtime_home.is_some_and(|rt| rt.starts_with(dir));
    let keep_shared = preserve_runtime_home
        .is_some_and(|rt| shared_runtime_home.is_some_and(|shared| rt.starts_with(shared)));
    if keep_dir {
        return socket_dir
            .and_then(|d| std::fs::remove_dir_all(d).err())
            .filter(|err| err.kind() != std::io::ErrorKind::NotFound);
    }
    remove_instance(
        dir,
        socket_dir,
        (!keep_shared).then_some(shared_runtime_home).flatten(),
    )
}

fn binding_matches_launch(stored: &StoredBinding, uri: &str, launch: &SessionLaunch) -> bool {
    stored.control_channel_uri.as_deref() == Some(uri)
        && stored.session_bind_token == launch.session_bind_token
        && stored
            .external_session_id
            .as_deref()
            .is_none_or(|id| id == launch.external_session_id)
}

impl HostLauncher for OpenCodeLauncher {
    type Handle = Arc<OpenCodeHost>;

    fn start<'a>(
        &'a self,
        slot_key: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<Arc<OpenCodeHost>>, PoolError>> {
        Box::pin(async move {
            if !self.backend.uses_contained_launch() {
                return self.start_shared(slot_key, instance_id).await;
            }
            let agent = self.staged.lock().get(slot_key).cloned().ok_or_else(|| {
                PoolError::LaunchRefused(format!("opencode: no agent staged for host {slot_key}"))
            })?;
            self.start_contained(&agent, instance_id).await
        })
    }

    /// Trusts only the daemon-private record, which must name this exact URI; a control socket must sit in its agent's home.
    fn connect<'a>(
        &'a self,
        control_channel_uri: &'a str,
    ) -> Io<'a, Result<Arc<OpenCodeHost>, PoolError>> {
        Box::pin(async move {
            let (endpoint, instance_id) = parse_host_uri(control_channel_uri).ok_or_else(|| {
                PoolError::Launch(format!("not an opencode host uri: {control_channel_uri}"))
            })?;
            let dir = self.config.state_dir.join(&instance_id);
            let record = read_record(&dir)?;
            if record.control_channel_uri != control_channel_uri {
                return Err(PoolError::Launch(format!(
                    "host instance {instance_id} answers at another endpoint"
                )));
            }
            let password = std::fs::read_to_string(dir.join(PASSWORD_FILE)).map_err(|err| {
                PoolError::Launch(format!("no host instance {instance_id}: {err}"))
            })?;
            let mut host = self.host(endpoint, dir.clone(), password.trim())?;
            host.worktree = record.worktree;
            if record.agent_id.is_none()
                && let Some(runtime_home) = &record.runtime_home
                && !runtime_home.starts_with(&dir)
            {
                host.shared_runtime_home = Some(runtime_home.clone());
            }
            if let Endpoint::Unix(sock) = &host.endpoint {
                let agent_id = record.agent_id.as_deref().ok_or_else(|| {
                    PoolError::Launch(format!("contained host {instance_id} names no agent"))
                })?;
                let home = std::fs::canonicalize(self.config.daemon_state_dir())
                    .map_err(|err| PoolError::Launch(format!("daemon state dir: {err}")))
                    .and_then(|state| agent_home_dir(&state, agent_id).map_err(launch_error))?;
                if !sock.starts_with(&home) {
                    return Err(PoolError::Launch(format!(
                        "control socket {} is not in agent {agent_id}'s home",
                        sock.display()
                    )));
                }
                host.socket_dir = sock.parent().map(Path::to_path_buf);
                host.pid = record.launcher.ok_or_else(|| {
                    PoolError::Launch(format!("contained host {instance_id} has no launcher pid"))
                })?;
            }
            self.identify(&mut host).await?;
            if let (Some(acct_home), Some(rt_home)) = (&record.account_home, &record.runtime_home) {
                host.oauth_lease = self.oauth_leases.lease_for_reattached(
                    acct_home,
                    rt_home,
                    &instance_id,
                    &host.pid,
                )?;
            }
            Ok(Arc::new(host))
        })
    }

    fn is_alive(&self, handle: &Arc<OpenCodeHost>) -> bool {
        self.backend.is_alive(&handle.pid)
    }

    fn stop<'a>(&'a self, handle: &'a Arc<OpenCodeHost>) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            // `is_alive` folds an unprovable liveness into false, so only the backend's stop may prove exit.
            self.backend.stop(&handle.pid).await?;
            let preserve_rt = match &handle.oauth_lease {
                Some(lease) => {
                    let outcome = self.oauth_leases.release_after_stop(lease)?;
                    (outcome == oauth_lease::WriteBackOutcome::DeferredReloginActive)
                        .then_some(lease.runtime_home.as_path())
                }
                None => None,
            };
            match cleanup_host_instance(
                &handle.dir,
                handle.socket_dir.as_deref(),
                handle.shared_runtime_home.as_deref(),
                preserve_rt,
            ) {
                Some(err) => Err(PoolError::Launch(format!("removing host directory: {err}"))),
                None => Ok(()),
            }
        })
    }

    fn write_binding<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let stored = StoredBinding::from(binding);
            let _sidecar = self.sidecar.lock();
            let mut held = handle.read_bindings()?;
            if held.contains(&stored) {
                return Ok(());
            }
            held.retain(|held| held.session_bind_token != stored.session_bind_token);
            held.push(stored);
            handle.write_bindings(&held)
        })
    }

    /// Only a live sidecar binding is ever held; the live host then names the session tagged with it.
    fn lookup<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>> {
        Box::pin(async move {
            let Ok(record) = read_record(&handle.dir) else {
                return Ok(HostLookup::Unknown);
            };
            if record.isolation_version != HOST_ISOLATION_VERSION || record.runtime_home.is_none() {
                return Ok(HostLookup::Unknown);
            }
            let token = &binding.session_bind_token;
            let Some(stored) = handle
                .read_bindings()?
                .into_iter()
                .find(|stored| stored.session_bind_token == *token && !stored.unbound)
            else {
                return Ok(HostLookup::Unknown);
            };
            let path = format!("/api/session?limit=50&search={}", token.replace(':', "%3A"));
            let found = handle
                .call(Method::GET, &path, None)
                .await?
                .ok("search sessions")?;
            let sessions = found["data"].as_array().ok_or_else(|| {
                PoolError::Launch("opencode: session search reply has no data list".into())
            })?;
            let binding = SessionBinding::from(stored);
            let external_session_id = sessions
                .iter()
                .find(|session| tag_matches(session, &binding))
                .and_then(|session| session["id"].as_str().map(str::to_owned));
            Ok(HostLookup::Held(HostBinding {
                binding,
                external_session_id,
            }))
        })
    }

    fn stored_binding<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .read_bindings()?
                .into_iter()
                .find(|stored| stored.session_bind_token == session_bind_token)
                .map(|stored| DurableBinding {
                    unbound: stored.unbound,
                    binding: stored.into(),
                }))
        })
    }

    fn remove_binding<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let _sidecar = self.sidecar.lock();
            let mut held = handle.read_bindings()?;
            held.retain(|held| held.session_bind_token != binding.session_bind_token);
            held.push(StoredBinding {
                unbound: true,
                ..StoredBinding::from(binding)
            });
            handle.write_bindings(&held)
        })
    }
}

/// Incremental SSE decoder yielding each event's joined `data:` payload.
#[derive(Default)]
struct SseDecoder {
    buffer: Vec<u8>,
    data: Vec<String>,
}

impl SseDecoder {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=newline).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
                continue;
            }
            let line = String::from_utf8_lossy(&line);
            if let Some(rest) = line.strip_prefix("data") {
                let rest = rest.strip_prefix(':').unwrap_or(rest);
                self.data
                    .push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
            }
        }
        events
    }
}

struct ActiveTurn {
    attempt: TurnAttempt,
    message_id: String,
    /// Set once `session.inbox.delivered` names `message_id`; events before that are not this turn's.
    delivered: bool,
    /// Adopted on reattach but not yet proven by the host: it reports nothing and a lost stream discards it silently.
    speculative: bool,
    /// The event stream generation an adopted turn is bound to; only that generation's events and loss concern it.
    stream: Option<u64>,
}

#[derive(Default)]
struct TurnState {
    active: Option<ActiveTurn>,
    accepted: VecDeque<(String, TurnAccepted)>,
    tool_names: BTreeMap<String, String>,
    /// `provider/model` of each step this process saw start, by assistant message id; a step first seen ending has no model and reports no usage.
    step_models: BTreeMap<String, String>,
    cumulative_input_tokens: u64,
}

struct SessionSlot {
    agent_id: String,
    /// The binding's own identity; every usage sample carries it, never the live session's.
    identity: SampleSession,
    /// The supervisor slot of the session's host: the account, or the account and agent when contained.
    host_slot: String,
    binding: SessionBinding,
    host: Arc<HostInstance<Arc<OpenCodeHost>>>,
    started: Instant,
    turn: Mutex<TurnState>,
    /// Serialises delivery and cancellation so a cancel never slips in before an acceptance.
    delivering: tokio::sync::Mutex<()>,
}

/// What one host event means for the session it names.
enum Effect {
    Text(TurnAttempt, String),
    Tool(TurnAttempt, ToolCallEvent),
    Usage(TurnAttempt, UsageSample),
    /// A failed turn carries the provider evidence, reported before the settle.
    Settled(TurnAttempt, TurnOutcome, Option<ProviderSignal>),
}

impl SessionSlot {
    /// Folds one event in; returns what to report, attributing only to the delivered attempt.
    fn apply_from(&self, stream: u64, kind: &str, data: &Value) -> Option<Effect> {
        let mut turn = self.turn.lock();
        if let Some(active) = turn.active.as_ref()
            && (active.speculative || active.stream.is_some_and(|bound| bound != stream))
        {
            return None;
        }
        if kind == "session.inbox.delivered" {
            if let Some(active) = turn.active.as_mut()
                && data["inboxID"] == active.message_id.as_str()
            {
                active.delivered = true;
            }
            return None;
        }
        let active = turn.active.as_mut().filter(|active| active.delivered)?;
        let attempt = active.attempt.clone();
        match kind {
            "session.step.started" => {
                let step = data["assistantMessageID"].as_str()?;
                let model = &data["model"];
                let (provider, id) = (model["providerID"].as_str()?, model["id"].as_str()?);
                turn.step_models
                    .insert(step.to_owned(), format!("{provider}/{id}"));
                None
            }
            "session.text.delta" => {
                let delta = data["delta"].as_str().filter(|delta| !delta.is_empty())?;
                Some(Effect::Text(attempt, delta.to_owned()))
            }
            "session.tool.input.started" => {
                let (id, name) = (data["id"].as_str()?, data["name"].as_str()?);
                turn.tool_names.insert(id.to_owned(), name.to_owned());
                None
            }
            "session.tool.called" => {
                let id = data["id"].as_str()?.to_owned();
                let name = turn.tool_names.remove(&id)?;
                Some(Effect::Tool(
                    attempt,
                    ToolCallEvent {
                        id,
                        name,
                        arguments_json: data["input"].to_string(),
                    },
                ))
            }
            "session.step.ended" => {
                let step = data["assistantMessageID"].as_str()?;
                let model_key = turn.step_models.remove(step)?;
                let tokens = &data["tokens"];
                let count = |value: &Value| value.as_f64().unwrap_or(0.0) as u64;
                let call = CallUsage {
                    call_key: format!("{}#{step}", attempt.intent_key),
                    model_key,
                    uncached_input_tokens: count(&tokens["input"]),
                    cached_read_tokens: count(&tokens["cache"]["read"]),
                    // opencode reports one cache-write count without a TTL; 5m is the provider default.
                    cache_write_5m_tokens: count(&tokens["cache"]["write"]),
                    output_tokens: count(&tokens["output"]),
                    reasoning_tokens: count(&tokens["reasoning"]),
                    // opencode reports 0 for an unpriced model, so only a positive cost is a price.
                    cost_micros: data["cost"]
                        .as_f64()
                        .filter(|cost| *cost > 0.0)
                        .map(|cost| (cost * 1_000_000.0).round() as u64),
                    ..CallUsage::default()
                };
                let input = call.uncached_input_tokens
                    + call.cached_read_tokens
                    + call.cache_write_5m_tokens;
                turn.cumulative_input_tokens += input;
                Some(Effect::Usage(
                    attempt,
                    UsageSample {
                        context_tokens: input + call.output_tokens,
                        cumulative_input_tokens: turn.cumulative_input_tokens,
                        elapsed: self.started.elapsed(),
                        session: Some(self.identity.clone()),
                        call: Some(call),
                    },
                ))
            }
            "session.execution.succeeded" => self.settle(&mut turn, TurnOutcome::Completed, None),
            "session.execution.interrupted" => self.settle(&mut turn, TurnOutcome::Cancelled, None),
            "session.execution.failed" => {
                let (outcome, signal) = failure(&data["error"]);
                self.settle(&mut turn, outcome, signal)
            }
            _ => None,
        }
    }

    fn settle(
        &self,
        turn: &mut TurnState,
        outcome: TurnOutcome,
        signal: Option<ProviderSignal>,
    ) -> Option<Effect> {
        turn.tool_names.clear();
        turn.step_models.clear();
        turn.active
            .take()
            .map(|active| Effect::Settled(active.attempt, outcome, signal))
    }

    /// What losing `stream` does to the active turn: a speculative one is dropped silently, one bound to another generation is untouched, any other fails.
    fn stream_lost(&self, stream: u64) -> Option<Effect> {
        let mut turn = self.turn.lock();
        match turn.active.as_ref() {
            Some(active) if active.speculative => {
                turn.active = None;
                None
            }
            Some(active) if active.stream.is_some_and(|bound| bound != stream) => None,
            Some(_) => self.settle(
                &mut turn,
                TurnOutcome::Failed("opencode event stream ended".into()),
                None,
            ),
            None => None,
        }
    }

    /// Settles the active attempt regardless of delivery, for cancels and lost streams.
    fn settle_now(&self, outcome: TurnOutcome) -> Option<Effect> {
        self.settle(&mut self.turn.lock(), outcome, None)
    }

    /// Settles `attempt` only while it is the active one, so a cancel of a finished turn never settles its successor.
    fn settle_attempt(
        &self,
        attempt: &TurnAttempt,
        outcome: TurnOutcome,
        signal: Option<ProviderSignal>,
    ) -> Option<Effect> {
        let mut turn = self.turn.lock();
        match turn.active.as_ref() {
            Some(active) if active.attempt == *attempt => self.settle(&mut turn, outcome, signal),
            _ => None,
        }
    }

    fn accepted(&self, intent_key: &str) -> Option<TurnAccepted> {
        self.turn
            .lock()
            .accepted
            .iter()
            .find(|(key, _)| key == intent_key)
            .map(|(_, accepted)| accepted.clone())
    }

    fn remember(&self, intent_key: &str, accepted: &TurnAccepted) {
        let mut turn = self.turn.lock();
        turn.accepted
            .push_back((intent_key.to_owned(), accepted.clone()));
        if turn.accepted.len() > ACCEPTED_INTENTS_KEPT {
            turn.accepted.pop_front();
        }
    }
}

/// The provider evidence in a failed execution's `error`, if opencode attributes the failure to the provider.
fn failure_signal(error: &Value) -> Option<ProviderSignal> {
    let nested = &error["data"];
    let fields = |name: &str| [&error[name], &nested[name]];
    let status = ["statusCode", "status"]
        .into_iter()
        .flat_map(fields)
        .find_map(|value| {
            value
                .as_u64()
                .and_then(|status| u16::try_from(status).ok())
                .filter(|status| (100..600).contains(status))
        });
    let tag = ["type", "name", "_tag", "code"]
        .into_iter()
        .flat_map(fields)
        .find_map(Value::as_str)
        .unwrap_or_default();
    let message = [
        error.as_str(),
        error["message"].as_str(),
        nested["message"].as_str(),
        error["responseBody"].as_str(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let header = |name: &str| {
        let headers = [&error["responseHeaders"], &nested["responseHeaders"]];
        headers
            .into_iter()
            .filter_map(Value::as_object)
            .flatten()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.trim().parse().ok())
            })
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    let retry_after_ms = header("retry-after-ms")
        .or_else(|| header("retry-after").map(|seconds| seconds * 1000.0))
        .map(|ms| ms.round() as u64)
        .or_else(|| wait_ms(&message));
    provider_signal(
        &Failure {
            source: "opencode",
            status,
            tag,
            message: &message,
            retry_after_ms,
        },
        chrono::Utc::now(),
    )
}

#[derive(Default)]
struct Shared {
    sessions: Mutex<BTreeMap<String, Arc<SessionSlot>>>,
    observer: Option<Arc<dyn TurnObserver>>,
    /// The event stream currently attached to each host, by control channel URI; a stream drops out the moment it ends.
    live_streams: Mutex<BTreeMap<String, u64>>,
    next_stream: std::sync::atomic::AtomicU64,
}

impl Shared {
    async fn report(&self, agent_id: &str, effect: Effect) {
        let Some(observer) = &self.observer else {
            return;
        };
        match effect {
            Effect::Text(attempt, delta) => observer.on_text(agent_id, &attempt, &delta).await,
            Effect::Tool(attempt, call) => observer.on_tool_call(agent_id, &attempt, call).await,
            Effect::Usage(attempt, sample) => {
                observer.on_attempt_usage(agent_id, &attempt, sample).await;
            }
            Effect::Settled(attempt, outcome, signal) => {
                if let Some(signal) = signal {
                    observer.on_provider_error(agent_id, &attempt, signal).await;
                }
                observer.on_turn_settled(agent_id, &attempt, outcome).await;
            }
        }
    }

    async fn dispatch(&self, stream: u64, payload: &str) {
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let (Some(kind), Some(session_id)) =
            (event["type"].as_str(), event["data"]["sessionID"].as_str())
        else {
            return;
        };
        let Some(slot) = self.sessions.lock().get(session_id).cloned() else {
            return;
        };
        if let Some(effect) = slot.apply_from(stream, kind, &event["data"]) {
            self.report(&slot.agent_id, effect).await;
        }
    }

    /// Fails every in-flight turn on `uri` that this stream carried: events lost with it can no longer be attributed.
    async fn stream_lost(&self, uri: &str, stream: u64) {
        for (agent_id, effect) in self.lose_stream(uri, stream, || {}) {
            self.report(&agent_id, effect).await;
        }
    }

    /// Drops `stream` as the host's live generation and decides every slot on it, all under the lock [`Self::promote`] checks that generation with, so an adoption sees either the loss or an adopted turn the loss then fails. `between` runs after the drop and before the decisions.
    fn lose_stream(&self, uri: &str, stream: u64, between: impl FnOnce()) -> Vec<(String, Effect)> {
        let mut live = self.live_streams.lock();
        if live.get(uri) == Some(&stream) {
            live.remove(uri);
        }
        between();
        let slots: Vec<_> = self
            .sessions
            .lock()
            .values()
            .filter(|slot| slot.host.control_channel_uri == uri)
            .cloned()
            .collect();
        slots
            .iter()
            .filter_map(|slot| Some((slot.agent_id.clone(), slot.stream_lost(stream)?)))
            .collect()
    }

    /// Makes a speculative adopted turn real, only while `stream` is still the host's live generation; the check and the promotion share one lock with [`Self::lose_stream`]. `gap` runs between them.
    fn promote(
        &self,
        slot: &SessionSlot,
        attempt: &TurnAttempt,
        stream: u64,
        delivered: bool,
        gap: impl FnOnce(),
    ) -> bool {
        let live = self.live_streams.lock();
        let current = live.get(&slot.host.control_channel_uri) == Some(&stream);
        gap();
        let mut turn = slot.turn.lock();
        match turn.active.as_mut() {
            Some(active) if current && active.speculative && active.attempt == *attempt => {
                active.speculative = false;
                active.delivered = delivered;
                true
            }
            _ => false,
        }
    }
}

struct DetachedHost<'a> {
    uri: &'a str,
    endpoint: Endpoint,
    instance_id: String,
    dir: PathBuf,
    record: HostRecord,
    host_slot: String,
}

pub struct OpenCodeServe {
    supervisor: SharedHostSupervisor<OpenCodeLauncher>,
    shared: Arc<Shared>,
    streams: Mutex<BTreeMap<String, AbortHandle>>,
    /// Serialises stream setup so one host never gets two event streams.
    stream_setup: tokio::sync::Mutex<()>,
    /// Serialises per-slot binding reservation against final OAuth host teardown.
    slot_lifecycle: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl OpenCodeServe {
    pub fn new(host: Arc<dyn ProcessHost>, config: OpenCodeConfig) -> Self {
        let backend = Arc::new(ProcessServe::with_config(config.clone(), host));
        Self::with_backend(config, backend)
    }

    /// An adapter whose host processes come from `backend`; everything above the OS process is real.
    pub fn with_backend(config: OpenCodeConfig, backend: Arc<dyn ServeBackend>) -> Self {
        Self {
            supervisor: SharedHostSupervisor::new(OpenCodeLauncher::new(config, backend)),
            shared: Arc::new(Shared::default()),
            streams: Mutex::new(BTreeMap::new()),
            stream_setup: tokio::sync::Mutex::new(()),
            slot_lifecycle: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("observer is attached before the adapter is shared")
            .observer = Some(observer);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.shared.observer.as_ref()
    }

    pub fn supervisor(&self) -> &SharedHostSupervisor<OpenCodeLauncher> {
        &self.supervisor
    }

    fn slot(&self, external_session_id: &str) -> Result<Arc<SessionSlot>, PoolError> {
        self.shared
            .sessions
            .lock()
            .get(external_session_id)
            .cloned()
            .ok_or_else(|| {
                PoolError::TurnRejected(format!(
                    "opencode session {external_session_id} is not attached"
                ))
            })
    }

    fn launcher(&self) -> &OpenCodeLauncher {
        self.supervisor.launcher()
    }

    /// The supervisor slot of `key`'s host: one per account, or one per agent so no two agents share a sandbox.
    fn host_slot(&self, key: &SessionKey) -> String {
        match self.launcher().backend.uses_contained_launch() {
            true => format!("{}\u{0}{}", key.account_key, key.agent_id),
            false => key.account_key.clone(),
        }
    }

    fn host_slot_for_record(&self, record: &HostRecord) -> String {
        match (
            self.launcher().backend.uses_contained_launch(),
            record.agent_id.as_deref(),
        ) {
            (true, Some(agent_id)) => format!("{}\u{0}{}", record.account_key, agent_id),
            _ => record.account_key.clone(),
        }
    }

    fn slot_lock(&self, slot_key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.slot_lifecycle
            .lock()
            .entry(slot_key.to_owned())
            .or_default()
            .clone()
    }

    fn drop_stream(&self, uri: &str) {
        if let Some(abort) = self.streams.lock().remove(uri) {
            abort.abort();
        }
        self.shared.live_streams.lock().remove(uri);
    }

    async fn finish_stopped_detached_oauth(
        &self,
        host: &DetachedHost<'_>,
        rt_home: &Path,
        lease: &oauth_lease::OAuthLease,
    ) -> Result<(), PoolError> {
        let removed = self
            .supervisor
            .remove_if_uri(&host.host_slot, host.uri)
            .await?;
        if !removed {
            let outcome = self.launcher().oauth_leases.release_after_stop(lease)?;
            let socket_dir = match &host.endpoint {
                Endpoint::Unix(sock) => sock.parent(),
                Endpoint::Tcp(_) => None,
            };
            let shared_rt = host
                .record
                .agent_id
                .is_none()
                .then_some(rt_home)
                .filter(|rt| !rt.starts_with(&host.dir));
            let preserve_rt = (outcome == oauth_lease::WriteBackOutcome::DeferredReloginActive)
                .then_some(rt_home);
            let _ = cleanup_host_instance(&host.dir, socket_dir, shared_rt, preserve_rt);
        }
        self.drop_stream(host.uri);
        Ok(())
    }

    /// Completes detached unbind and OAuth write-back directly when durable records prove the host already exited.
    async fn try_terminate_exited_detached(
        &self,
        host: &DetachedHost<'_>,
        launch: &SessionLaunch,
    ) -> Result<Option<TerminateOutcome>, PoolError> {
        let launcher = self.launcher();
        if !launcher.has_matching_binding(&host.dir, host.uri, launch)? {
            return Ok(None);
        }
        let oauth_record = match (&host.record.account_home, &host.record.runtime_home) {
            (Some(acct_home), Some(rt_home)) => launcher.oauth_leases.lease_record_for_runtime(
                acct_home,
                rt_home,
                &host.instance_id,
                host.record.launcher.as_ref(),
            )?,
            _ => None,
        };
        let pid = host
            .record
            .launcher
            .as_ref()
            .or_else(|| oauth_record.as_ref().and_then(|(_, pid)| pid.as_ref()));
        let Some(pid) = pid else {
            return Ok(None);
        };
        if !matches!(launcher.backend.liveness(pid), Liveness::Exited | Liveness::Reused) {
            return Ok(None);
        }
        let Some(has_active_bindings) =
            launcher.mark_binding_unbound_in_dir(&host.dir, host.uri, launch)?
        else {
            return Ok(None);
        };
        let has_in_memory = self
            .shared
            .sessions
            .lock()
            .values()
            .any(|other| other.host.control_channel_uri == host.uri);
        if !has_in_memory && !has_active_bindings {
            if let (Some(_), Some(rt_home), Some((lease, _))) = (
                &host.record.account_home,
                &host.record.runtime_home,
                oauth_record,
            ) {
                self.finish_stopped_detached_oauth(host, rt_home, &lease)
                    .await?;
            } else {
                self.drop_stream(host.uri);
            }
        }
        Ok(Some(TerminateOutcome::NotRunning))
    }

    /// Stops and releases an OAuth-leased host after detached unbind when no active sessions or bindings remain.
    async fn release_detached_oauth_host(&self, host: &DetachedHost<'_>) -> Result<(), PoolError> {
        let (Some(acct_home), Some(rt_home)) =
            (&host.record.account_home, &host.record.runtime_home)
        else {
            return Ok(());
        };
        let has_in_memory = self
            .shared
            .sessions
            .lock()
            .values()
            .any(|other| other.host.control_channel_uri == host.uri);
        if has_in_memory || self.launcher().has_active_bindings(&host.dir)? {
            return Ok(());
        }
        match self.launcher().connect(host.uri).await {
            Ok(handle) => {
                if handle.oauth_lease.is_some() {
                    if !self
                        .supervisor
                        .remove_if_uri(&host.host_slot, host.uri)
                        .await?
                    {
                        self.launcher().stop(&handle).await?;
                    }
                    self.drop_stream(host.uri);
                }
                Ok(())
            }
            Err(connect_err) => {
                let Some((lease, lease_pid)) = self
                    .launcher()
                    .oauth_leases
                    .lease_record_for_runtime(
                        acct_home,
                        rt_home,
                        &host.instance_id,
                        host.record.launcher.as_ref(),
                    )?
                else {
                    return Ok(());
                };
                let pid = host
                    .record
                    .launcher
                    .as_ref()
                    .or(lease_pid.as_ref())
                    .ok_or_else(|| {
                        PoolError::Unverified(format!(
                            "opencode: detached OAuth host unreachable ({connect_err}) without verifiable PID"
                        ))
                    })?;
                match self.launcher().backend.liveness(pid) {
                    Liveness::Exited | Liveness::Reused => {}
                    Liveness::Alive => self.launcher().backend.stop(pid).await?,
                    Liveness::Unknown => {
                        return Err(PoolError::Unverified(format!(
                            "opencode: cannot prove detached OAuth host pid {} exited",
                            pid.pid
                        )));
                    }
                }
                self.finish_stopped_detached_oauth(host, rt_home, &lease)
                    .await
            }
        }
    }

    /// `key`'s live host; a contained one that must start does so for this agent and `spec`'s workspace.
    async fn ensure_host(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<Arc<HostInstance<Arc<OpenCodeHost>>>, PoolError> {
        let slot = self.host_slot(key);
        let launcher = self.launcher();
        if launcher.backend.uses_contained_launch() {
            let directory = launch_directory(spec)?;
            let worktree = std::fs::canonicalize(&directory).map_err(|err| {
                PoolError::LaunchRefused(format!("opencode session directory {directory}: {err}"))
            })?;
            let daemon_state_dir = launcher.config.daemon_state_dir();
            let extra_user_homes: Vec<&Path> = spec
                .env
                .get("HOME")
                .map(|home| Path::new(home.as_str()))
                .into_iter()
                .collect();
            let account_home =
                home::resolve_account_home(daemon_state_dir, &key.account_key, &extra_user_homes)?;
            if account_home.is_none() {
                tracing::warn!(
                    code = "opencode_account_home_missing",
                    account_key = %key.account_key,
                    agent_id = %key.agent_id,
                    "no registered local opencode account home; launching with empty per-agent XDG runtime home"
                );
            }
            let runtime_home = home::prepare_agent_runtime_home(
                daemon_state_dir,
                &key.agent_id,
                &key.account_key,
                &extra_user_homes,
            )?;
            let mcp_endpoint = launcher.config.mcp_endpoint(&key.agent_id, &spec.env);
            let mcp_endpoint = match &launcher.config.mcp_bridge {
                Some(_) => Some(mcp_endpoint?),
                None => mcp_endpoint.ok(),
            };
            launcher.staged.lock().insert(
                slot.clone(),
                AgentHost {
                    account_key: key.account_key.clone(),
                    agent_id: key.agent_id.clone(),
                    worktree,
                    runtime_home,
                    account_home,
                    mcp_endpoint,
                    role: spec.role(),
                    folder_env: launch_folder_env(&spec.env),
                },
            );
        }
        self.supervisor.ensure(&slot).await
    }

    /// The `akort` MCP server body a launch registers; fails closed when a bridge is configured without endpoint or bearer.
    fn mcp_server(&self, key: &SessionKey, spec: &LaunchSpec) -> Result<Option<Value>, PoolError> {
        let config = &self.launcher().config;
        let Some(bridge) = &config.mcp_bridge else {
            return Ok(None);
        };
        let endpoint = config.mcp_endpoint(&key.agent_id, &spec.env)?;
        let bearer = spec
            .env
            .get(ENV_AGENT_TOKEN)
            .map(|bearer| bearer.trim())
            .filter(|bearer| !bearer.is_empty())
            .ok_or_else(|| {
                PoolError::LaunchRefused(format!(
                    "opencode: MCP bridge configured but the launch carries no {ENV_AGENT_TOKEN}"
                ))
            })?;
        Ok(Some(json!({ "config": {
            "type": "local",
            "command": bridge_command(bridge, &endpoint),
            "environment": { (ENV_AGENT_TOKEN): bearer },
            "enabled": true,
        }})))
    }

    /// The current host for `key`, refusing a binding prepared for any other host.
    async fn bound_host(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
    ) -> Result<Arc<HostInstance<Arc<OpenCodeHost>>>, PoolError> {
        let slot = self.host_slot(key);
        let slot_lock = self.slot_lock(&slot);
        let _guard = slot_lock.lock().await;
        self.supervisor.reserve_binding(&slot, binding).await?;
        let instance = self.ensure_host(key, spec).await?;
        if binding.control_channel_uri.as_deref() != Some(&instance.control_channel_uri) {
            return Err(PoolError::BindingMismatch(
                "host was replaced during launch".into(),
            ));
        }
        Ok(instance)
    }

    /// Subscribes to the host's event stream before any prompt, so no turn event can precede it.
    async fn ensure_stream(
        &self,
        instance: &Arc<HostInstance<Arc<OpenCodeHost>>>,
    ) -> Result<(), PoolError> {
        let _setup = self.stream_setup.lock().await;
        let uri = instance.control_channel_uri.clone();
        if self.shared.live_streams.lock().contains_key(&uri) {
            return Ok(());
        }
        let host = &instance.handle;
        let request = host
            .request_builder(Method::GET, "/api/event")
            .header(ACCEPT, "text/event-stream")
            .body(Full::new(Bytes::new()))
            .map_err(|err| PoolError::Launch(format!("building request: {err}")))?;
        let response = tokio::time::timeout(host.timeout, host.send(request))
            .await
            .map_err(|_| PoolError::Launch("event stream did not open".into()))?
            .map_err(|err| PoolError::Launch(format!("event stream: {err}")))?;
        if response.status() != StatusCode::OK {
            return Err(PoolError::Launch(format!(
                "event stream: HTTP {}",
                response.status()
            )));
        }
        let shared = self.shared.clone();
        let stream = shared
            .next_stream
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        shared.live_streams.lock().insert(uri.clone(), stream);
        let task = tokio::spawn(pump_events(shared, uri.clone(), stream, response));
        self.streams.lock().insert(uri, task.abort_handle());
        Ok(())
    }

    fn register(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        instance: Arc<HostInstance<Arc<OpenCodeHost>>>,
        external_session_id: &str,
    ) -> SessionLaunch {
        let slot = Arc::new(SessionSlot {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(binding.session_gen),
            host_slot: self.host_slot(key),
            binding: binding.clone(),
            host: instance,
            started: Instant::now(),
            turn: Mutex::new(TurnState::default()),
            delivering: tokio::sync::Mutex::new(()),
        });
        self.shared
            .sessions
            .lock()
            .insert(external_session_id.to_owned(), slot);
        SessionLaunch {
            pid: None,
            start_identity: None,
            external_session_id: external_session_id.to_owned(),
            control_channel_uri: binding.control_channel_uri.clone(),
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: None,
        }
    }

    async fn host_for(
        &self,
        launch: &SessionLaunch,
    ) -> Result<(Arc<SessionSlot>, Arc<OpenCodeHost>), PoolError> {
        let slot = self.slot(&launch.external_session_id)?;
        if launch.control_channel_uri.as_deref() != Some(&slot.host.control_channel_uri) {
            return Err(PoolError::BindingMismatch(
                "launch names another host".into(),
            ));
        }
        let host = slot.host.handle.clone();
        Ok((slot, host))
    }
}

impl Drop for OpenCodeServe {
    fn drop(&mut self) {
        for stream in self.streams.lock().values() {
            stream.abort();
        }
    }
}

async fn pump_events(
    shared: Arc<Shared>,
    uri: String,
    stream: u64,
    mut response: http::Response<Incoming>,
) {
    let mut sse = SseDecoder::default();
    while let Some(Ok(frame)) = response.body_mut().frame().await {
        let Ok(data) = frame.into_data() else {
            continue;
        };
        for payload in sse.push(&data) {
            shared.dispatch(stream, &payload).await;
        }
    }
    shared.stream_lost(&uri, stream).await;
}

fn launch_directory(spec: &LaunchSpec) -> Result<String, PoolError> {
    if !spec.cwd.is_absolute() || !spec.cwd.is_dir() {
        return Err(PoolError::LaunchRefused(format!(
            "opencode session directory {:?} must be an existing absolute directory",
            spec.cwd
        )));
    }
    spec.cwd
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| PoolError::LaunchRefused("session directory is not UTF-8".into()))
}

fn model_ref(spec: &LaunchSpec) -> Result<Option<Value>, PoolError> {
    let Some(model) = spec.model.as_deref() else {
        return Ok(None);
    };
    let (provider, id) = model
        .split_once('/')
        .filter(|(provider, id)| !provider.is_empty() && !id.is_empty())
        .ok_or_else(|| {
            PoolError::LaunchRefused(format!("opencode model {model:?} must be provider/model"))
        })?;
    Ok(Some(json!({ "providerID": provider, "id": id })))
}

/// The committed transcript a replacement session never saw, as a preamble to the turn text.
fn replay_preamble(replay: &HandoffReplay) -> String {
    let mut text = format!(
        "[Earlier conversation (transcript {}..={}) you have not seen]\n",
        replay.covered_from, replay.covered_to
    );
    if let Some(summary) = &replay.summary {
        text.push_str(&format!("Summary: {summary}\n"));
    }
    for message in &replay.messages {
        text.push_str(&format!("[{}] {}\n", message.role, message.text));
    }
    text.push_str("[End of earlier conversation]\n\n");
    text
}

impl Observed for OpenCodeServe {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        OpenCodeServe::with_observer(self, observer)
    }
}

impl RuntimeAdapter for OpenCodeServe {
    fn adapter_key(&self) -> &'static str {
        "opencode"
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::Multiplexed
    }

    /// Ensures the reconnectable host; its URI is persisted before any session RPC.
    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            let slot_lock = self.slot_lock(&self.host_slot(key));
            let _guard = slot_lock.lock().await;
            let instance = self.ensure_host(key, spec).await?;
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
        Box::pin(async move {
            let directory = launch_directory(spec)?;
            let model = model_ref(spec)?;
            let mcp = self.mcp_server(key, spec)?;
            let instance = self.bound_host(key, spec, binding).await?;
            instance.handle.admits(&directory)?;
            self.ensure_stream(&instance).await?;
            if let Some(server) = &mcp {
                instance.handle.register_mcp(&directory, server).await?;
            }
            let mut body = json!({
                "id": session_id_for(binding),
                "title": session_title(&key.agent_id, binding),
                "metadata": { "akort": akort_tag(&key.agent_id, binding) },
                "location": { "directory": directory },
            });
            if let Some(model) = model {
                body["model"] = model;
            }
            let created = instance
                .handle
                .call(Method::POST, "/api/session", Some(&body))
                .await?
                .launch_ok("create session")?;
            let session = &created["data"];
            if !tag_matches(session, binding) {
                return Err(PoolError::BindingMismatch(
                    "host returned a session not tagged with this binding".into(),
                ));
            }
            let external_session_id = session["id"]
                .as_str()
                .ok_or_else(|| PoolError::Launch("created session has no id".into()))?;
            let launch = self.register(key, binding, instance, external_session_id);
            binding.check(RuntimeClass::Multiplexed, &launch)?;
            Ok(launch)
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let directory = launch_directory(spec)?;
            let mcp = self.mcp_server(key, spec)?;
            let instance = self.bound_host(key, spec, binding).await?;
            instance.handle.admits(&directory)?;
            self.ensure_stream(&instance).await?;
            let host = &instance.handle;
            if let Some(server) = &mcp {
                host.register_mcp(&directory, server).await?;
            }
            let mut session = host.session(external_session_id).await?.ok_or_else(|| {
                PoolError::LaunchRefused(format!("host has no session {external_session_id}"))
            })?;
            if session["location"]["directory"] != directory.as_str() {
                return Err(PoolError::LaunchRefused(format!(
                    "session {external_session_id} lives in {} not {directory}",
                    session["location"]["directory"]
                )));
            }
            let mut metadata = match session["metadata"].take() {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            };
            metadata.insert("akort".into(), akort_tag(&key.agent_id, binding));
            let patch = json!({
                "title": session_title(&key.agent_id, binding),
                "metadata": metadata,
            });
            host.call(
                Method::PATCH,
                &format!("/api/session/{external_session_id}"),
                Some(&patch),
            )
            .await?
            .launch_ok("tag session")?;
            let launch = self.register(key, binding, instance, external_session_id);
            binding.check(RuntimeClass::Multiplexed, &launch)?;
            Ok(launch)
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            let slot = self.host_slot(key);
            let slot_lock = self.slot_lock(&slot);
            let _guard = slot_lock.lock().await;
            let launcher = self.launcher();
            if let Some(uri) = binding.control_channel_uri.as_deref() {
                let agent_id = launcher
                    .backend
                    .uses_contained_launch()
                    .then_some(key.agent_id.as_str());
                if !launcher.owned_by(uri, &key.account_key, agent_id) {
                    return Err(ReattachRefused::Mismatch);
                }
                launcher.verify_reattach_homes(uri, key)?;
            }
            let target = self.supervisor.reattach(&slot, binding).await?;
            self.ensure_stream(&target.instance)
                .await
                .map_err(|_| ReattachRefused::Mismatch)?;
            let launch = self.register(key, binding, target.instance, &target.external_session_id);
            Ok(Reattached {
                launch,
                session_gen: binding.session_gen,
            })
        })
    }

    /// Unbinds the session and interrupts its turn; stops and releases an OAuth-leased host when its last session ends.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let maybe_slot = self
                .shared
                .sessions
                .lock()
                .get(&launch.external_session_id)
                .cloned();
            let Some(slot) = maybe_slot else {
                let meta = launch
                    .control_channel_uri
                    .as_deref()
                    .and_then(|uri| {
                        parse_host_uri(uri).map(|(endpoint, instance_id)| (uri, endpoint, instance_id))
                    })
                    .and_then(|(uri, endpoint, instance_id)| {
                        let dir = self.launcher().config.state_dir.join(&instance_id);
                        read_record(&dir)
                            .ok()
                            .filter(|record| record.control_channel_uri == uri)
                            .map(|record| {
                                let host_slot = self.host_slot_for_record(&record);
                                DetachedHost {
                                    uri,
                                    endpoint,
                                    instance_id,
                                    dir,
                                    record,
                                    host_slot,
                                }
                            })
                    });
                let slot_lock = meta.as_ref().map(|host| self.slot_lock(&host.host_slot));
                let _guard = match &slot_lock {
                    Some(lock) => Some(lock.lock().await),
                    None => None,
                };
                if let Some(host) = &meta
                    && let Some(outcome) = self
                        .try_terminate_exited_detached(host, launch)
                        .await?
                {
                    return Ok(outcome);
                }
                let outcome = terminate_detached(&self.supervisor, launch, "opencode").await?;
                if let Some(host) = meta {
                    self.release_detached_oauth_host(&host).await?;
                }
                return Ok(outcome);
            };
            let slot_lock = self.slot_lock(&slot.host_slot);
            let _guard = slot_lock.lock().await;
            if let Some(effect) = slot.settle_now(TurnOutcome::Cancelled) {
                let path = format!("/api/session/{}/interrupt", launch.external_session_id);
                if let Err(err) = slot.host.handle.call(Method::POST, &path, None).await {
                    tracing::warn!(%err, "could not interrupt a terminated opencode session");
                }
                self.shared.report(&slot.agent_id, effect).await;
            }
            let unbound = self
                .supervisor
                .unbind(&slot.host_slot, &slot.binding, &launch.external_session_id)
                .await?;
            if !unbound {
                return Err(PoolError::BindingMismatch(format!(
                    "opencode: no host proof that binding {} is gone",
                    slot.binding.session_bind_token
                )));
            }
            let has_other_sessions = self
                .shared
                .sessions
                .lock()
                .iter()
                .any(|(id, other)| {
                    id != &launch.external_session_id && Arc::ptr_eq(&other.host, &slot.host)
                });
            let release_oauth_host = slot.host.handle.oauth_lease.is_some()
                && !has_other_sessions
                && !self.launcher().has_active_bindings(&slot.host.handle.dir)?;
            if release_oauth_host {
                if !self
                    .supervisor
                    .remove_if_uri(&slot.host_slot, &slot.host.control_channel_uri)
                    .await?
                {
                    self.launcher().stop(&slot.host.handle).await?;
                }
                self.drop_stream(&slot.host.control_channel_uri);
            }
            self.shared
                .sessions
                .lock()
                .remove(&launch.external_session_id);
            Ok(TerminateOutcome::NotRunning)
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let (slot, host) = self.host_for(launch).await?;
            let _delivering = slot.delivering.lock().await;
            let intent_key = &turn.attempt.intent_key;
            if let Some(accepted) = slot.accepted(intent_key) {
                return Ok(accepted);
            }
            let session_id = &launch.external_session_id;
            let message_id = message_id_for(session_id, intent_key);
            let accepted = TurnAccepted {
                runtime_ack_id: message_id.clone(),
            };
            if host.holds_message(session_id, &message_id).await? {
                slot.remember(intent_key, &accepted);
                return Ok(accepted);
            }
            {
                let mut state = slot.turn.lock();
                if let Some(active) = &state.active {
                    return Err(PoolError::Launch(format!(
                        "session busy: turn {} is still running",
                        active.attempt.turn_id
                    )));
                }
                state.active = Some(ActiveTurn {
                    attempt: turn.attempt.clone(),
                    message_id: message_id.clone(),
                    delivered: false,
                    speculative: false,
                    stream: None,
                });
            }
            let delivered = async {
                self.ensure_stream(&slot.host).await?;
                let text = match &turn.replay {
                    Some(replay) => format!("{}{}", replay_preamble(replay), turn.text),
                    None => turn.text.clone(),
                };
                let body = json!({
                    "id": message_id,
                    "text": text,
                    "metadata": { "akort": {
                        "intent_key": intent_key,
                        "turn_id": turn.attempt.turn_id,
                        "turn_generation": turn.attempt.turn_generation,
                    }},
                });
                host.call(
                    Method::POST,
                    &format!("/api/session/{session_id}/prompt"),
                    Some(&body),
                )
                .await?
                .turn_ok("prompt")
            };
            if let Err(err) = delivered.await {
                let mut state = slot.turn.lock();
                if state
                    .active
                    .as_ref()
                    .is_some_and(|active| active.attempt == turn.attempt)
                {
                    state.active = None;
                }
                return Err(err);
            }
            slot.remember(intent_key, &accepted);
            Ok(accepted)
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            let (slot, host) = match self.host_for(launch).await {
                Ok(found) => found,
                Err(err) => return TurnReconcile::Unknown(err.to_string()),
            };
            if let Some(accepted) = slot.accepted(intent_key) {
                return TurnReconcile::Accepted(accepted);
            }
            let message_id = message_id_for(&launch.external_session_id, intent_key);
            match host
                .holds_message(&launch.external_session_id, &message_id)
                .await
            {
                Ok(true) => TurnReconcile::Accepted(TurnAccepted {
                    runtime_ack_id: message_id,
                }),
                Ok(false) => TurnReconcile::NotExecuted,
                Err(err) => TurnReconcile::Unknown(err.to_string()),
            }
        })
    }

    /// Drops the prompt if still queued, else interrupts; `session.execution.interrupted` then settles it.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let (slot, host) = self.host_for(launch).await?;
            let _delivering = slot.delivering.lock().await;
            let Some((message_id, delivered)) = slot
                .turn
                .lock()
                .active
                .as_ref()
                .filter(|active| active.attempt == *attempt)
                .map(|active| (active.message_id.clone(), active.delivered))
            else {
                return Ok(());
            };
            let session_id = &launch.external_session_id;
            if !delivered {
                let dropped = host
                    .call(
                        Method::DELETE,
                        &format!("/api/session/{session_id}/inbox/{message_id}"),
                        None,
                    )
                    .await?;
                if dropped.status.is_success() {
                    if let Some(effect) = slot.settle_now(TurnOutcome::Cancelled) {
                        self.shared.report(&slot.agent_id, effect).await;
                    }
                    return Ok(());
                }
            }
            host.call(
                Method::POST,
                &format!("/api/session/{session_id}/interrupt"),
                None,
            )
            .await?
            .turn_ok("interrupt")?;
            Ok(())
        })
    }

    /// The message id is the provider's identity of the turn, known once this adapter has accepted the attempt.
    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move {
            let slot = self.slot(&launch.external_session_id).ok()?;
            slot.accepted(&attempt.intent_key)
                .map(|accepted| accepted.runtime_ack_id)
        })
    }

    /// Re-adopts a prompt the host proves is queued or in its running turn, bound to the event stream generation it was proven on, or settles one its idle marker closed. Until proven the turn is speculative and reports nothing; a stream lost meanwhile discards it and the call is refused.
    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session_id = &launch.external_session_id;
            let message_id = message_id_for(session_id, &attempt.intent_key);
            if provider_turn_id != Some(message_id.as_str()) {
                return Err(PoolError::BindingMismatch(
                    "opencode: the provider turn id does not name this attempt".into(),
                ));
            }
            let (slot, host) = self.host_for(launch).await?;
            let _delivering = slot.delivering.lock().await;
            let already_accepted = slot.accepted(&attempt.intent_key).is_some();
            let unproven = |what: &str| PoolError::Launch(format!("opencode: {what}"));
            let uri = &slot.host.control_channel_uri;
            let stream = self.shared.live_streams.lock().get(uri).copied();
            {
                let mut state = slot.turn.lock();
                match &state.active {
                    Some(active)
                        if active.attempt == *attempt
                            && active.message_id == message_id
                            && !active.speculative =>
                    {
                        return Ok(());
                    }
                    Some(_) => {
                        return Err(PoolError::BindingMismatch(format!(
                            "opencode: another turn is already tracked for {session_id}"
                        )));
                    }
                    None if already_accepted => return Ok(()),
                    None => {
                        let Some(stream) = stream else {
                            return Err(unproven("the event stream is not attached to this host"));
                        };
                        state.active = Some(ActiveTurn {
                            attempt: attempt.clone(),
                            message_id: message_id.clone(),
                            delivered: false,
                            speculative: true,
                            stream: Some(stream),
                        });
                    }
                }
            }
            let stream = stream.expect("a speculative turn is only installed on a live stream");
            let still_ours = |turn: &TurnState| {
                turn.active
                    .as_ref()
                    .is_some_and(|active| active.attempt == *attempt)
            };
            let adopted: Result<PromptState, PoolError> = async {
                let mut last = None;
                for _ in 0..ADOPTION_PROBES {
                    match host.prompt_state(session_id, &message_id).await? {
                        PromptState::Absent => {
                            return Err(PoolError::TurnRejected(format!(
                                "opencode: the host holds no prompt {message_id}"
                            )));
                        }
                        PromptState::Open { active: false } => {
                            return Err(unproven(
                                "the host shows no execution running the open turn",
                            ));
                        }
                        state => last = Some(state),
                    }
                }
                let last = last.expect("at least one probe ran");
                // The one promotion step: nothing was reported before it, and it only happens on the stream generation every probe ran against.
                let delivered = !matches!(last, PromptState::Queued);
                let promoted = self
                    .shared
                    .promote(&slot, attempt, stream, delivered, || {});
                match promoted {
                    true => Ok(last),
                    false => Err(unproven(
                        "the event stream was lost while the turn was being adopted",
                    )),
                }
            }
            .await;
            match adopted {
                Ok(last) => {
                    slot.remember(
                        &attempt.intent_key,
                        &TurnAccepted {
                            runtime_ack_id: message_id,
                        },
                    );
                    // Events between the last probe and promotion were not heard, so one more look settles what they would have.
                    let confirmed = host
                        .prompt_state(session_id, &message_id_for(session_id, &attempt.intent_key))
                        .await
                        .ok();
                    if matches!(
                        confirmed,
                        Some(PromptState::Open { .. } | PromptState::Closed(_))
                    ) && let Some(active) = slot.turn.lock().active.as_mut()
                    {
                        active.delivered = true;
                    }
                    let closing = match (last, confirmed) {
                        (PromptState::Closed(marker), _)
                        | (_, Some(PromptState::Closed(marker))) => Some(marker),
                        _ => None,
                    };
                    if let Some(marker) = closing
                        && let Some(effect) =
                            slot.settle_attempt(attempt, marker.outcome, marker.signal)
                    {
                        self.shared.report(&slot.agent_id, effect).await;
                    }
                    Ok(())
                }
                Err(error) => {
                    let mut state = slot.turn.lock();
                    if still_ours(&state) {
                        state.active = None;
                    }
                    Err(error)
                }
            }
        })
    }

    /// Drops a prompt only while the host proves it still queued, and calls one terminal only when its own idle marker exists. opencode has no prompt-scoped interrupt, so a running prompt is `Unknown` rather than risk interrupting a successor.
    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let session_id = &launch.external_session_id;
            if provider_turn_id != message_id_for(session_id, &attempt.intent_key) {
                return CancelOutcome::Unknown;
            }
            let Ok((slot, host)) = self.host_for(launch).await else {
                return CancelOutcome::Unknown;
            };
            let _delivering = slot.delivering.lock().await;
            match host.prompt_state(session_id, provider_turn_id).await {
                Ok(PromptState::Closed(_)) => CancelOutcome::AlreadyTerminal,
                Ok(PromptState::Queued) => {
                    // Dropping an item the host already delivered is a no-op that still succeeds, so only a re-read proves it.
                    let path = format!("/api/session/{session_id}/inbox/{provider_turn_id}");
                    let dropped = host.call(Method::DELETE, &path, None).await;
                    if !dropped.is_ok_and(|dropped| dropped.status.is_success()) {
                        return CancelOutcome::Unknown;
                    }
                    match host.prompt_state(session_id, provider_turn_id).await {
                        Ok(PromptState::Absent) => {
                            if let Some(effect) =
                                slot.settle_attempt(attempt, TurnOutcome::Cancelled, None)
                            {
                                self.shared.report(&slot.agent_id, effect).await;
                            }
                            CancelOutcome::Cancelled
                        }
                        Ok(PromptState::Closed(_)) => CancelOutcome::AlreadyTerminal,
                        _ => CancelOutcome::Unknown,
                    }
                }
                _ => CancelOutcome::Unknown,
            }
        })
    }
}

pub(crate) const OPENCODE_COMPETING_ORCHESTRATION_TOOLS: &[&str] =
    &["task", "todowrite", "todoread"];
pub(crate) const OPENCODE_WRITE_TOOLS: &[&str] = &["write", "edit", "patch"];

pub fn opencode_disabled_tools(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut tools = OPENCODE_COMPETING_ORCHESTRATION_TOOLS.to_vec();
    if role.is_some_and(role_is_read_only) {
        tools.extend_from_slice(OPENCODE_WRITE_TOOLS);
    }
    tools
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    pub const OPENCODE_COMPETING_ORCHESTRATION_TOOLS: &[&str] =
        super::OPENCODE_COMPETING_ORCHESTRATION_TOOLS;
    pub const OPENCODE_WRITE_TOOLS: &[&str] = super::OPENCODE_WRITE_TOOLS;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_uri_round_trips_and_rejects_foreign_shapes() {
        assert_eq!(
            parse_host_uri("http://127.0.0.1:4096#0190-ab"),
            Some((
                Endpoint::Tcp("http://127.0.0.1:4096".into()),
                "0190-ab".into()
            ))
        );
        let sock = PathBuf::from(format!(
            "/state/agent-home/a/oc/{}/control.sock",
            instance_dir_name("0190-ab")
        ));
        let uri = Endpoint::Unix(sock.clone()).uri("0190-ab");
        assert_eq!(
            parse_host_uri(&uri),
            Some((Endpoint::Unix(sock), "0190-ab".into()))
        );
        for bad in [
            "unix:///state/agent-home/a/oc/0123456789ab/control.sock#0190-ab".to_owned(),
            uri.replace("/oc/", "/xx/"),
            uri.replace("control.sock", "other.sock"),
            uri.replace("/state/", "/state/../"),
            uri.replace("unix:///", "unix://"),
        ] {
            assert_eq!(parse_host_uri(&bad), None, "{bad}");
        }
        for bad in [
            "http://127.0.0.1:4096",
            "http://127.0.0.1:4096#",
            "http://example.com:4096#x",
            "https://127.0.0.1:4096#x",
            "http://127.0.0.1:4096#../etc",
            "uds:///run/x.sock#x",
        ] {
            assert_eq!(parse_host_uri(bad), None, "{bad}");
        }
    }

    #[test]
    fn ids_are_deterministic_prefixed_and_distinct() {
        let a = SessionBinding {
            resume_attempt_id: "a".into(),
            session_gen: 1,
            session_bind_token: "bind:1".into(),
            control_channel_uri: None,
        };
        let b = SessionBinding {
            session_bind_token: "bind:2".into(),
            ..a.clone()
        };
        assert_eq!(session_id_for(&a), session_id_for(&a.clone()));
        assert_ne!(session_id_for(&a), session_id_for(&b));
        assert!(session_id_for(&a).starts_with("ses_"));
        let m = message_id_for("ses_1", "intent");
        assert!(m.starts_with("msg_"));
        assert_eq!(m, message_id_for("ses_1", "intent"));
        assert_ne!(m, message_id_for("ses_2", "intent"));
    }

    /// A backend whose host liveness is unprovable: `is_alive` is false, yet stop cannot prove exit.
    #[derive(Default)]
    struct UnprovableBackend(std::sync::atomic::AtomicU32);

    impl ServeBackend for UnprovableBackend {
        fn start<'a>(
            &'a self,
            _: &'a Path,
            _: u16,
            _: &'a str,
            _: &'a BTreeMap<String, String>,
        ) -> Io<'a, Result<(), PoolError>> {
            Box::pin(async { Err(PoolError::Launch("unused".into())) })
        }

        fn identify(&self, _: u32) -> Option<HostPid> {
            None
        }

        fn is_alive(&self, _: &HostPid) -> bool {
            false
        }

        fn liveness(&self, _: &HostPid) -> Liveness {
            Liveness::Unknown
        }

        fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
            Box::pin(async {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(PoolError::Unverified("liveness unknown".into()))
            })
        }
    }

    #[tokio::test]
    async fn stop_never_assumes_exit_when_liveness_is_unprovable() {
        let dir = std::env::temp_dir().join(format!("akort-opencode-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let backend = Arc::new(UnprovableBackend::default());
        let launcher = OpenCodeLauncher::new(OpenCodeConfig::default(), backend.clone());
        let handle = Arc::new(
            launcher
                .host(
                    Endpoint::Tcp("http://127.0.0.1:1".into()),
                    dir.clone(),
                    "pw",
                )
                .unwrap(),
        );
        assert!(!launcher.is_alive(&handle));
        assert!(matches!(
            launcher.stop(&handle).await,
            Err(PoolError::Unverified(_))
        ));
        assert_eq!(backend.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(dir.exists(), "an unproven host keeps its instance dir");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A contained host that is not seen alive; `exits` is whether its stop proves it gone.
    struct SilentBackend {
        exits: bool,
    }

    impl ServeBackend for SilentBackend {
        fn start<'a>(
            &'a self,
            _: &'a Path,
            _: u16,
            _: &'a str,
            _: &'a BTreeMap<String, String>,
        ) -> Io<'a, Result<(), PoolError>> {
            Box::pin(async { Err(PoolError::Launch("unused".into())) })
        }

        fn uses_contained_launch(&self) -> bool {
            true
        }

        fn start_for_agent<'a>(
            &'a self,
            serve: &'a AgentServe<'a>,
        ) -> Io<'a, Result<ServeListener, PoolError>> {
            let control_sock = serve.workdir.join("sock").join(CONTROL_SOCKET_FILE);
            Box::pin(async {
                Ok(ServeListener::Unix {
                    control_sock,
                    pid: HostPid {
                        pid: 4242,
                        start_identity: "boot:1".into(),
                    },
                })
            })
        }

        fn identify(&self, _: u32) -> Option<HostPid> {
            None
        }

        fn is_alive(&self, _: &HostPid) -> bool {
            false
        }

        fn liveness(&self, _: &HostPid) -> Liveness {
            match self.exits {
                true => Liveness::Exited,
                false => Liveness::Unknown,
            }
        }

        fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
            Box::pin(async {
                match self.exits {
                    true => Ok(()),
                    false => Err(PoolError::Unverified("liveness unknown".into())),
                }
            })
        }
    }

    #[tokio::test]
    async fn a_host_that_never_got_ready_is_over_only_once_its_exit_is_proven() {
        let stray = PoolError::MayStillRun(Some(StrayProcess {
            pid: 4242,
            start_identity: "boot:1".into(),
        }));
        let gone = PoolError::NeverRan(NotRun::NotReady("opencode"));
        for (exits, expected) in [(false, stray), (true, gone)] {
            let state_dir =
                std::env::temp_dir().join(format!("akort-opencode-{}", uuid::Uuid::now_v7()));
            let config = OpenCodeConfig {
                state_dir: state_dir.clone(),
                ..OpenCodeConfig::default()
            };
            let launcher = OpenCodeLauncher::new(config, Arc::new(SilentBackend { exits }));
            let runtime_home = state_dir.join("home");
            create_private_dir(&runtime_home).unwrap();
            let agent = AgentHost {
                account_key: "acct".into(),
                agent_id: "agent".into(),
                worktree: state_dir.clone(),
                runtime_home,
                account_home: None,
                mcp_endpoint: None,
                role: None,
                folder_env: BTreeMap::new(),
            };
            let failed = launcher.start_contained(&agent, "instance").await.err();
            assert_eq!(failed, Some(expected));
            assert_eq!(
                state_dir.join("instance").exists(),
                !exits,
                "a host that may run keeps its records"
            );
            let _ = std::fs::remove_dir_all(&state_dir);
        }
    }

    #[test]
    fn a_launch_refusal_names_the_status_and_never_the_body() {
        let reply = HttpReply {
            status: StatusCode::BAD_REQUEST,
            body: Bytes::from_static(b"bad key sk-secret"),
        };
        assert_eq!(
            reply.launch_ok("create session"),
            Err(PoolError::LaunchRefused(
                "create session: HTTP 400 Bad Request".into()
            ))
        );
    }

    #[tokio::test]
    async fn a_missing_binary_refuses_the_launch_permanently() {
        let state_dir =
            std::env::temp_dir().join(format!("akort-opencode-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(state_dir.join("ws")).unwrap();
        let adapter = OpenCodeServe::new(
            Arc::new(ProcfsHost),
            OpenCodeConfig {
                binary: state_dir.join("no-such-opencode"),
                state_dir: state_dir.clone(),
                ..OpenCodeConfig::default()
            },
        );
        let key = SessionKey {
            agent_id: "agent".into(),
            harness_key: "opencode".into(),
            provider_key: "opencode".into(),
            account_key: "acct".into(),
        };
        let spec = LaunchSpec {
            cwd: state_dir.join("ws"),
            ..LaunchSpec::default()
        };
        let refused = adapter.prepare(&key, &spec).await;
        let _ = std::fs::remove_dir_all(&state_dir);
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(message)) if message.contains("spawning")),
            "{refused:?}"
        );
    }

    #[test]
    fn launch_io_errors_split_refusals_from_transient_failures() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::NotFound, ErrorKind::PermissionDenied] {
            assert!(matches!(
                launch_io_error("x".into(), &Error::from(kind)),
                PoolError::LaunchRefused(_)
            ));
        }
        assert!(matches!(
            launch_io_error("x".into(), &Error::from(ErrorKind::Interrupted)),
            PoolError::Launch(_)
        ));
    }

    #[test]
    fn rpc_client_errors_refuse_but_server_and_throttle_errors_stay_transient() {
        let reply = |status| HttpReply {
            status,
            body: Bytes::from_static(b"{}"),
        };
        assert!(matches!(
            reply(StatusCode::BAD_REQUEST).launch_ok("create"),
            Err(PoolError::LaunchRefused(_))
        ));
        assert!(matches!(
            reply(StatusCode::BAD_GATEWAY).launch_ok("create"),
            Err(PoolError::Launch(_))
        ));
        assert!(matches!(
            reply(StatusCode::BAD_REQUEST).turn_ok("prompt"),
            Err(PoolError::TurnRejected(_))
        ));
        for status in [
            StatusCode::BAD_GATEWAY,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::REQUEST_TIMEOUT,
        ] {
            assert!(matches!(
                reply(status).turn_ok("prompt"),
                Err(PoolError::Launch(_))
            ));
        }
    }

    #[test]
    fn sse_decoder_handles_split_chunks_and_comments() {
        let mut sse = SseDecoder::default();
        assert!(sse.push(b"data: {\"a\"").is_empty());
        assert_eq!(sse.push(b":1}\r\n\r\n: heartbeat\n\n"), vec!["{\"a\":1}"]);
    }

    fn slot_with_active(message_id: &str) -> SessionSlot {
        let host = Arc::new(HostInstance {
            control_channel_uri: "http://127.0.0.1:1#x".into(),
            handle: Arc::new(OpenCodeHost {
                endpoint: Endpoint::Tcp("http://127.0.0.1:1".into()),
                authorization: HeaderValue::from_static("Basic x"),
                dir: PathBuf::new(),
                pid: HostPid {
                    pid: 0,
                    start_identity: String::new(),
                },
                client: new_client(),
                timeout: Duration::from_secs(1),
                worktree: None,
                socket_dir: None,
                shared_runtime_home: None,
                oauth_lease: None,
            }),
        });
        SessionSlot {
            agent_id: "agent".into(),
            identity: SampleSession::default(),
            host_slot: "acct".into(),
            binding: SessionBinding {
                resume_attempt_id: "a".into(),
                session_gen: 1,
                session_bind_token: "bind:1".into(),
                control_channel_uri: None,
            },
            host,
            started: Instant::now(),
            turn: Mutex::new(TurnState {
                active: Some(ActiveTurn {
                    attempt: TurnAttempt {
                        intent_key: "i".into(),
                        turn_id: "t".into(),
                        turn_generation: 1,
                    },
                    message_id: message_id.into(),
                    delivered: false,
                    speculative: false,
                    stream: None,
                }),
                ..TurnState::default()
            }),
            delivering: tokio::sync::Mutex::new(()),
        }
    }

    #[test]
    fn usage_names_the_step_and_model_the_host_reported() {
        let slot = slot_with_active("msg_ours");
        slot.apply_from(
            0,
            "session.inbox.delivered",
            &json!({ "inboxID": "msg_ours" }),
        );
        let ended = |id: &str| json!({ "assistantMessageID": id, "cost": 0, "tokens": { "input": 10, "output": 2 } });
        assert!(
            slot.apply_from(0, "session.step.ended", &ended("msg_s1"))
                .is_none(),
            "a step first seen ending has no model, so it reports nothing"
        );
        slot.apply_from(
            0,
            "session.step.started",
            &json!({ "assistantMessageID": "msg_s2", "model": { "providerID": "anthropic", "id": "sonnet" } }),
        );
        let Some(Effect::Usage(_, sample)) =
            slot.apply_from(0, "session.step.ended", &ended("msg_s2"))
        else {
            panic!("a step seen starting reports usage");
        };
        let call = sample.call.unwrap();
        assert_eq!(
            (call.call_key.as_str(), call.model_key.as_str()),
            ("i#msg_s2", "anthropic/sonnet")
        );
        assert_eq!(sample.cumulative_input_tokens, 10);
        assert!(
            slot.apply_from(0, "session.step.ended", &ended("msg_s2"))
                .is_none()
        );
    }

    #[test]
    fn a_speculative_or_foreign_generation_turn_hears_nothing() {
        let slot = slot_with_active("msg_ours");
        let text = json!({ "delta": "x" });
        {
            let mut turn = slot.turn.lock();
            let active = turn.active.as_mut().unwrap();
            active.delivered = true;
            active.speculative = true;
            active.stream = Some(1);
        }
        assert!(slot.apply_from(1, "session.text.delta", &text).is_none());
        assert!(
            slot.apply_from(1, "session.execution.succeeded", &json!({}))
                .is_none()
        );
        assert!(slot.stream_lost(1).is_none());
        assert!(
            slot.turn.lock().active.is_none(),
            "a lost stream discards a speculative turn without a word"
        );

        slot.turn.lock().active = Some(ActiveTurn {
            attempt: TurnAttempt {
                intent_key: "i".into(),
                turn_id: "t".into(),
                turn_generation: 1,
            },
            message_id: "msg_ours".into(),
            delivered: true,
            speculative: false,
            stream: Some(1),
        });
        assert!(slot.apply_from(9, "session.text.delta", &text).is_none());
        assert!(matches!(
            slot.apply_from(1, "session.text.delta", &text),
            Some(Effect::Text(..))
        ));
        assert!(slot.stream_lost(9).is_none());
        assert!(matches!(
            slot.stream_lost(1),
            Some(Effect::Settled(_, TurnOutcome::Failed(_), None))
        ));
    }

    fn speculative_slot_on_stream_one() -> (Arc<Shared>, Arc<SessionSlot>, TurnAttempt, String) {
        let shared = Arc::new(Shared::default());
        let slot = Arc::new(slot_with_active("msg_ours"));
        let attempt = {
            let mut turn = slot.turn.lock();
            let active = turn.active.as_mut().unwrap();
            active.speculative = true;
            active.stream = Some(1);
            active.attempt.clone()
        };
        let uri = slot.host.control_channel_uri.clone();
        shared.sessions.lock().insert("ses".into(), slot.clone());
        shared.live_streams.lock().insert(uri.clone(), 1);
        (shared, slot, attempt, uri)
    }

    #[test]
    fn promotion_and_stream_loss_never_interleave() {
        let (shared, slot, attempt, uri) = speculative_slot_on_stream_one();
        let (reached, reached_rx) = std::sync::mpsc::channel::<()>();
        let losing = std::sync::Mutex::new(None);
        let promoted = shared.promote(&slot, &attempt, 1, true, || {
            let (shared, uri) = (shared.clone(), uri.clone());
            let loss = std::thread::spawn(move || {
                shared.lose_stream(&uri, 1, || {
                    let _ = reached.send(());
                })
            });
            assert!(
                reached_rx.recv_timeout(Duration::from_millis(200)).is_err(),
                "the stream was lost between the generation check and the promotion"
            );
            *losing.lock().unwrap() = Some(loss);
        });
        let effects = losing.lock().unwrap().take().unwrap().join().unwrap();
        assert!(promoted);
        assert!(
            matches!(
                effects.as_slice(),
                [(_, Effect::Settled(_, TurnOutcome::Failed(_), None))]
            ),
            "an adopted turn on a lost stream fails: it was adopted before the loss"
        );

        let (shared, slot, attempt, uri) = speculative_slot_on_stream_one();
        assert!(shared.lose_stream(&uri, 1, || {}).is_empty());
        assert!(slot.turn.lock().active.is_none());
        assert!(!shared.promote(&slot, &attempt, 1, true, || {}));
    }

    #[test]
    fn query_values_are_percent_encoded() {
        assert_eq!(query_escape("ab-1._~"), "ab-1._~");
        assert_eq!(query_escape("a b/c:d=e&"), "a%20b%2Fc%3Ad%3De%26");
    }

    #[test]
    fn events_before_our_message_is_delivered_are_not_attributed() {
        let slot = slot_with_active("msg_ours");
        let text = json!({ "delta": "x" });
        assert!(slot.apply_from(0, "session.text.delta", &text).is_none());
        assert!(
            slot.apply_from(0, "session.execution.succeeded", &json!({}))
                .is_none()
        );
        slot.apply_from(
            0,
            "session.inbox.delivered",
            &json!({ "inboxID": "msg_other" }),
        );
        assert!(slot.apply_from(0, "session.text.delta", &text).is_none());
        slot.apply_from(
            0,
            "session.inbox.delivered",
            &json!({ "inboxID": "msg_ours" }),
        );
        assert!(matches!(
            slot.apply_from(0, "session.text.delta", &text),
            Some(Effect::Text(_, delta)) if delta == "x"
        ));
        slot.apply_from(
            0,
            "session.tool.input.started",
            &json!({ "id": "c1", "name": "read" }),
        );
        assert!(matches!(
            slot.apply_from(0, "session.tool.called", &json!({ "id": "c1", "input": { "p": 1 } })),
            Some(Effect::Tool(_, call)) if call.name == "read" && call.arguments_json == r#"{"p":1}"#
        ));
        assert!(matches!(
            slot.apply_from(0, "session.execution.failed", &json!({ "error": { "message": "boom" } })),
            Some(Effect::Settled(_, TurnOutcome::Failed(message), None)) if message == "boom"
        ));
        assert!(
            slot.apply_from(0, "session.execution.succeeded", &json!({}))
                .is_none()
        );
    }

    #[cfg(windows)]
    #[test]
    fn write_durably_replaces_an_existing_file() {
        let dir = std::env::temp_dir().join(format!("akort-oc-durable-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        write_durably(&dir, "state.json", b"first").expect("first write");
        write_durably(&dir, "state.json", b"second").expect("replacing write");
        assert_eq!(
            std::fs::read(dir.join("state.json")).expect("read"),
            b"second"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("list")
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn contained_host_is_supervised_by_shim() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        use std::sync::OnceLock;

        let policy = ContainmentPolicy::new();
        if probe_containment_available(&policy).is_err() {
            return;
        }
        fn build_bin(pkg: &str, env_var: &str) -> PathBuf {
            if let Some(path) = std::env::var_os(env_var) {
                let path = PathBuf::from(path);
                assert!(path.is_file(), "{env_var} {path:?} is not a file");
                return std::fs::canonicalize(&path).unwrap_or(path);
            }
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let output = std::process::Command::new(cargo)
                .args(["build", "-p", pkg, "--message-format=json"])
                .stderr(Stdio::inherit())
                .output()
                .unwrap_or_else(|err| panic!("run cargo build for {pkg}: {err}"));
            assert!(output.status.success(), "cargo build -p {pkg} failed");
            let built = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|msg| msg["reason"] == "compiler-artifact")
                .filter(|msg| msg["target"]["name"] == pkg)
                .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
                .next_back()
                .unwrap_or_else(|| panic!("cargo reported no {pkg} executable"));
            std::fs::canonicalize(&built).unwrap_or(built)
        }
        static BINS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
        let (shim_binary, bridge_binary) = BINS
            .get_or_init(|| {
                (
                    build_bin("akort-shim", akort_shim::ENV_SHIM_BIN),
                    build_bin("akort-mcp-bridge", "AKORT_MCP_BRIDGE_BIN"),
                )
            })
            .clone();

        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akoc-{}", &id[id.len() - 8..]));
        let state_dir = root.join("s");
        let worktree = root.join("w");
        let workdir = state_dir.join("opencode/inst-shim");
        let bin = root.join("bin");
        for path in [&state_dir, &worktree, &workdir, &bin] {
            std::fs::create_dir_all(path).unwrap();
        }
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());

        let fake_opencode = bin.join("opencode");
        std::fs::write(&fake_opencode, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&fake_opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

        let serve = ProcessServe::with_config(
            OpenCodeConfig {
                binary: fake_opencode,
                state_dir: state_dir.join("opencode"),
                daemon_state_dir: Some(state_dir.clone()),
                containment: policy.with_extra_ro_path(&bin),
                bridge_path: Some(bridge_binary),
                shim_binary: Some(shim_binary),
                ..OpenCodeConfig::default()
            },
            Arc::new(ProcfsHost),
        );
        let runtime_home =
            home::prepare_agent_runtime_home(&state_dir, "a1", "acct", &[]).unwrap();
        let env = BTreeMap::new();
        let listener = serve
            .start_for_agent(&AgentServe {
                agent_id: "a1",
                instance_id: "inst-shim",
                worktree: &worktree,
                workdir: &workdir,
                runtime_home: &runtime_home,
                port: 19001,
                password: "secret-password",
                env: &env,
                mcp_endpoint: None,
            })
            .await
            .expect("contained opencode host starts under akort-shim");
        let ServeListener::Unix { pid, .. } = listener else {
            panic!("expected contained Unix listener, got {listener:?}");
        };
        let host_pid = pid.pid;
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
            .find(|&child_pid| {
                let Ok(status) = std::fs::read_to_string(format!("/proc/{child_pid}/status"))
                else {
                    return false;
                };
                let ppid = status
                    .lines()
                    .find_map(|line| line.strip_prefix("PPid:"))
                    .and_then(|rest| rest.trim().parse::<u32>().ok());
                if ppid != Some(host_pid) {
                    return false;
                }
                let comm =
                    std::fs::read_to_string(format!("/proc/{child_pid}/comm")).unwrap_or_default();
                comm.trim() == "bwrap"
            });
        assert!(
            bwrap_child.is_some(),
            "expected a bwrap child whose PPid equals akort-shim pid {host_pid}"
        );

        serve
            .stop(&pid)
            .await
            .expect("stop shim-supervised opencode host");
        let sockets = akort_shim::client::ShimClient::list(&state_dir.join(akort_shim::SHIMS_DIR))
            .expect("list shim sockets");
        assert!(
            sockets.is_empty(),
            "shim socket should be cleaned up: {sockets:?}"
        );
    }

    #[test]
    fn config_content_with_policy_suppresses_competing_and_read_only_tools() {
        let bridge = McpBridge {
            command: "/opt/akort-mcp-bridge".into(),
            args: vec!["stdio".into()],
        };
        let base = r#"{"model":"sonnet","tools":{"task":true,"bash":true,"write":true}}"#;
        let impl_cfg: Value = serde_json::from_str(
            &config_content_with_policy(
                Some(base),
                Some((&bridge, "/tmp/mcp.sock")),
                Some(CanonicalRole::Implementer),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(impl_cfg["model"], "sonnet");
        assert_eq!(impl_cfg["mcp"]["akort"]["enabled"], true);
        assert_eq!(impl_cfg["tools"]["task"], false);
        assert_eq!(impl_cfg["tools"]["todowrite"], false);
        assert_eq!(impl_cfg["tools"]["todoread"], false);
        assert_eq!(impl_cfg["tools"]["bash"], true);
        assert_eq!(impl_cfg["tools"]["write"], true);
        assert!(impl_cfg["tools"].get("edit").is_none());
        assert!(impl_cfg["tools"].get("patch").is_none());

        for role in [
            CanonicalRole::Researcher,
            CanonicalRole::Reviewer,
            CanonicalRole::SpecReviewer,
            CanonicalRole::Watcher,
        ] {
            let ro_cfg: Value = serde_json::from_str(
                &config_content_with_policy(Some(base), None, Some(role)).unwrap(),
            )
            .unwrap();
            assert!(ro_cfg.get("mcp").is_none());
            assert_eq!(ro_cfg["tools"]["task"], false);
            assert_eq!(ro_cfg["tools"]["todowrite"], false);
            assert_eq!(ro_cfg["tools"]["todoread"], false);
            assert_eq!(ro_cfg["tools"]["write"], false);
            assert_eq!(ro_cfg["tools"]["edit"], false);
            assert_eq!(ro_cfg["tools"]["patch"], false);
            assert_eq!(ro_cfg["tools"]["bash"], true);
        }
    }
}
