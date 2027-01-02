#![cfg(target_os = "linux")]

//! Real-bwrap proofs for the D5 sandbox: sealed token fd, ready handshake, egress forwarder, pgid teardown.

use crate::common;

use std::net::SocketAddr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_daemon_authz::agent_tokens::next_pin_generation;
use akort_daemon_containment::containment::egress::{
    EgressPolicy, SystemDnsResolver, spawn_egress_proxy,
};
use akort_daemon_containment::containment::{
    ContainedChild, ContainmentError, ContainmentMode, ContainmentPolicy, NetworkMode, SpawnIo,
    WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained, probe_containment_available,
    seal_agent_token,
};
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_mcp::mcp::{
    McpGateway, MintTokenSpec, bind_agent_mcp_uds, serve_mcp_uds_with_shutdown,
};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::{at, ids};
use akort_proto::v1;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};

const AGENT_ID: &str = "agent-s001";
const TOKEN: &str = "akort-test-bearer-0123456789abcdef";
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

struct ShortTempDir(PathBuf);

impl ShortTempDir {
    fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let suffix = &id[id.len() - 12..];
        let dir = PathBuf::from("/tmp").join(format!("akort-sbx-{suffix}"));
        std::fs::create_dir_all(&dir).expect("create short temp dir");
        Self(dir)
    }
}

impl Drop for ShortTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    _root: ShortTempDir,
    state_dir: PathBuf,
    worktree: PathBuf,
    sock_dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = ShortTempDir::new();
        let state_dir = root.0.join("state");
        let worktree = root.0.join("worktree");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        std::fs::create_dir_all(&worktree).expect("worktree");
        let sock_dir = ensure_agent_socket_dir(&state_dir, AGENT_ID).expect("agent socket dir");
        Self {
            _root: root,
            state_dir,
            worktree,
            sock_dir,
        }
    }

    fn spec(&self) -> WorkerSandboxSpec {
        WorkerSandboxSpec::new(AGENT_ID, &self.worktree, &self.sock_dir)
    }
}

fn bwrap_policy() -> Option<ContainmentPolicy> {
    let policy = ContainmentPolicy::new();
    match probe_containment_available(&policy) {
        Ok(_) => Some(policy),
        Err(error) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "bwrap containment unavailable: {error}"
            ));
            None
        }
    }
}

// The sandbox mounts the canonical path, so the exec path must be canonical too.
fn canonical(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or_else(|error| panic!("canonicalize {path:?}: {error}"))
}

/// `AKORT_MCP_BRIDGE_BIN` wins; otherwise the executable path comes from cargo's own build artifact.
fn bridge_binary() -> PathBuf {
    static BRIDGE: OnceLock<PathBuf> = OnceLock::new();
    BRIDGE
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("AKORT_MCP_BRIDGE_BIN") {
                let path = PathBuf::from(path);
                assert!(
                    path.is_file(),
                    "AKORT_MCP_BRIDGE_BIN {path:?} is not a file"
                );
                return canonical(path);
            }
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let output = std::process::Command::new(cargo)
                .args(["build", "-p", "akort-mcp-bridge", "--message-format=json"])
                .stderr(Stdio::inherit())
                .output()
                .expect("run cargo build for akort-mcp-bridge");
            assert!(
                output.status.success(),
                "cargo build -p akort-mcp-bridge failed"
            );
            let built = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|msg| msg["reason"] == "compiler-artifact")
                .filter(|msg| msg["target"]["name"] == "akort-mcp-bridge")
                .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
                .next_back()
                .expect("cargo reported no akort-mcp-bridge executable; set AKORT_MCP_BRIDGE_BIN");
            canonical(built)
        })
        .clone()
}

fn token_memfd(contents: &[u8]) -> OwnedFd {
    use std::io::{Seek, SeekFrom, Write};
    let fd = rustix::fs::memfd_create("akort-test-token", rustix::fs::MemfdFlags::CLOEXEC)
        .expect("memfd");
    let mut file = std::fs::File::from(fd);
    file.write_all(contents).expect("write memfd");
    file.seek(SeekFrom::Start(0)).expect("seek memfd");
    file.into()
}

async fn within<T>(what: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(STEP_TIMEOUT, fut)
        .await
        .unwrap_or_else(|_| panic!("timeout: {what}"))
}

async fn run_sh(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    script: &str,
) -> Result<Output, ContainmentError> {
    let contained = launch_contained(policy, spec, "/bin/sh", &["-c", script], SpawnIo::piped())?;
    assert_eq!(contained.mode, ContainmentMode::Contained);
    Ok(within("worker exit", contained.child.wait_with_output())
        .await
        .expect("wait worker"))
}

fn stdout_of(output: &Output) -> String {
    assert!(
        output.status.success(),
        "worker failed: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn descendants(root: u32) -> Vec<u32> {
    let mut parents = Vec::new();
    for entry in std::fs::read_dir("/proc").expect("read /proc").flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let after_comm = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
        if let Some(ppid) = after_comm
            .split_whitespace()
            .nth(1)
            .and_then(|f| f.parse::<u32>().ok())
        {
            parents.push((pid, ppid));
        }
    }
    let mut found = vec![root];
    let mut index = 0;
    while index < found.len() {
        let parent = found[index];
        found.extend(
            parents
                .iter()
                .filter(|(_, p)| *p == parent)
                .map(|(c, _)| *c),
        );
        index += 1;
    }
    found
}

async fn assert_all_gone(pids: &[u32]) {
    for pid in pids {
        let Some(raw) = i32::try_from(*pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        else {
            continue;
        };
        match rustix::process::pidfd_open(raw, rustix::process::PidfdFlags::empty()) {
            Err(rustix::io::Errno::SRCH) => {}
            Err(error) => panic!("pidfd_open({pid}): {error}"),
            Ok(pidfd) => {
                #[allow(deprecated)] // AsyncFd::register is unsafe and the crate forbids unsafe
                let watch = tokio::io::unix::AsyncFd::new(pidfd).expect("watch pidfd");
                within(&format!("pid {pid} exit"), watch.readable())
                    .await
                    .expect("pidfd readable")
                    .retain_ready();
            }
        }
    }
}

async fn spawn_sleeper(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
) -> (ContainedChild, u32) {
    let contained = launch_contained(
        policy,
        spec,
        "/bin/sh",
        &["-c", "sleep 600"],
        SpawnIo::piped(),
    )
    .expect("launch sleeper");
    let pid = contained.child.id().expect("child pid");
    (contained, pid)
}

#[tokio::test]
async fn token_fd_closed_before_exec() {
    let Some(policy) = bwrap_policy() else { return };
    let fx = Fixture::new();
    let spec = fx
        .spec()
        .with_agent_token_fd(seal_agent_token(TOKEN).expect("seal"));
    let script = r#"for f in /proc/self/fd/*; do t=$(readlink "$f") && echo "${f##*/} $t"; done; printf 'TOKEN=%s\n' "$AKORT_AGENT_TOKEN""#;
    let out = stdout_of(&run_sh(&policy, &spec, script).await.expect("launch"));
    assert!(out.contains(&format!("TOKEN={TOKEN}")), "{out}");
    let open: Vec<&str> = out
        .lines()
        .filter(|l| !l.starts_with("TOKEN="))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert_eq!(
        open,
        ["0", "1", "2"],
        "only stdio may survive the sweep: {out}"
    );
    assert!(!out.contains("memfd"), "{out}");
}

#[tokio::test]
async fn token_read_failure_fails_closed() {
    let Some(policy) = bwrap_policy() else { return };
    let fx = Fixture::new();
    let marker = fx.worktree.join("ran");
    let script = format!("touch {}", marker.display());
    let spec = fx.spec().with_agent_token_fd(token_memfd(b""));
    let error = run_sh(&policy, &spec, &script)
        .await
        .expect_err("empty fd refused");
    assert!(
        matches!(error, ContainmentError::LaunchRefused { .. }),
        "{error:?}"
    );
    assert!(!marker.exists(), "worker ran despite unreadable token");
}

#[tokio::test]
async fn exit97_never_published_warm() {
    let Some(policy) = bwrap_policy() else { return };
    let fx = Fixture::new();
    let marker = fx.worktree.join("ran");
    let script = format!("touch {}", marker.display());
    // A blank line reads successfully but the `[ -n ]` arm of the trampoline must still exit 97.
    let spec = fx.spec().with_agent_token_fd(token_memfd(b"\n"));
    let result = launch_contained(
        &policy,
        &spec,
        "/bin/sh",
        &["-c", script.as_str()],
        SpawnIo::piped(),
    );
    assert!(
        matches!(result, Err(ContainmentError::LaunchRefused { .. })),
        "refused launch must not return a child"
    );
    assert!(!marker.exists());

    let ok = fx
        .spec()
        .with_agent_token_fd(seal_agent_token(TOKEN).expect("seal"));
    let warm = launch_contained(
        &policy,
        &ok,
        "/bin/sh",
        &["-c", script.as_str()],
        SpawnIo::piped(),
    )
    .expect("valid token launches");
    let output = within("warm exit", warm.child.wait_with_output())
        .await
        .expect("wait");
    assert!(output.status.success());
    assert!(marker.exists(), "valid launch must reach exec");
}

#[tokio::test]
async fn bearer_absent_from_cmdline() {
    let Some(policy) = bwrap_policy() else { return };
    let fx = Fixture::new();
    let spec = fx.spec().with_agent_bearer_token(TOKEN);
    let (contained, pid) = spawn_sleeper(&policy, &spec).await;
    let tree = descendants(pid);
    assert!(
        tree.len() >= 2,
        "expected bwrap plus sandbox processes: {tree:?}"
    );
    for pid in &tree {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_else(|error| panic!("cmdline of live pid {pid} unreadable: {error}"));
        assert!(!cmdline.is_empty(), "pid {pid} has an empty cmdline");
        assert!(
            !String::from_utf8_lossy(&cmdline).contains(TOKEN),
            "bearer leaked into argv of pid {pid}"
        );
    }
    contained.kill_process_group();
    let mut child = contained.child;
    let _ = within("reap", child.wait()).await;
    assert_all_gone(&tree).await;
}

#[tokio::test]
async fn claude_launch_runs_the_egress_forwarder_and_exports_the_proxy() {
    use akort_daemon_containment::containment::ENV_AGENT_TOKEN;
    use akort_daemon_containment::process::ProcfsHost;
    use akort_daemon_harness::adapters::claude::McpBridge;
    use akort_daemon_harness::adapters::{ClaudeCli, ClaudeConfig};
    use akort_daemon_kernel::session::{Prepared, SessionBinding, SessionKey};
    use akort_providers::pool::{LaunchSpec, RuntimeAdapter};

    let Some(policy) = bwrap_policy() else { return };
    let bridge = bridge_binary();
    let fx = Fixture::new();
    let _mcp = std::os::unix::net::UnixListener::bind(fx.sock_dir.join("mcp.sock")).expect("mcp");
    let _egress =
        std::os::unix::net::UnixListener::bind(fx.sock_dir.join("egress.sock")).expect("egress");
    let bin = fx.worktree.parent().expect("root").join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    let claude = bin.join("claude");
    common::write_program(
        &claude,
        "#!/bin/sh\necho \"proxy=${HTTPS_PROXY:-unset}\" > \"$FAKE_CLAUDE_LOG\"\ncat >/dev/null\n",
    );
    let log = fx.worktree.join("claude.log");
    let adapter = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary: canonical(claude),
            state_dir: Some(fx.state_dir.clone()),
            containment: policy.with_extra_ro_path(canonical(bin)),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            egress_proxy: true,
            bridge_path: Some(bridge),
            ..ClaudeConfig::default()
        },
    );
    let key = SessionKey {
        agent_id: AGENT_ID.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct".into(),
    };
    let spec = LaunchSpec {
        cwd: fx.worktree.clone(),
        model: None,
        env: [
            ("FAKE_CLAUDE_LOG".to_owned(), log.display().to_string()),
            (ENV_AGENT_TOKEN.to_owned(), TOKEN.to_owned()),
        ]
        .into(),
        scope_join: None,
        ..Default::default()
    };
    let binding = SessionBinding::fresh(Prepared {
        control_channel_uri: None,
    });
    let launch = within("claude spawn", adapter.spawn(&key, &spec, &binding))
        .await
        .expect("a contained claude launch with the forwarder");
    assert_eq!(
        adapter.containment_mode(&launch),
        Some(ContainmentMode::Contained)
    );
    within("claude terminate", adapter.terminate(&launch))
        .await
        .expect("terminate");
    let seen = std::fs::read_to_string(&log).expect("fake claude ran");
    assert!(
        seen.trim().starts_with("proxy=http://127.0.0.1:"),
        "the forwarder's proxy is exported before claude starts: {seen:?}"
    );
}

#[tokio::test]
async fn teardown_kills_pgid_no_leftovers() {
    let Some(policy) = bwrap_policy() else { return };
    let bridge = bridge_binary();
    let fx = Fixture::new();
    let egress_sock = fx.sock_dir.join("egress.sock");
    let _egress = std::os::unix::net::UnixListener::bind(&egress_sock).expect("bind egress");
    let spec = fx
        .spec()
        .with_network_mode(NetworkMode::EgressProxy {
            egress_sock_path: egress_sock,
        })
        .with_egress_forwarder(&bridge)
        .with_agent_token_fd(seal_agent_token(TOKEN).expect("seal"));
    let (contained, pid) = spawn_sleeper(&policy, &spec).await;
    let tree = descendants(pid);
    assert!(
        tree.len() >= 3,
        "bwrap, sandbox init, forwarder/sleeper expected: {tree:?}"
    );
    let pgid = rustix::process::getpgid(Some(
        rustix::process::Pid::from_raw(pid as i32).expect("pid"),
    ))
    .expect("pgid");
    assert_eq!(
        pgid.as_raw_nonzero().get() as u32,
        pid,
        "child leads its own group"
    );
    contained.kill_process_group();
    let mut child = contained.child;
    let _ = within("reap", child.wait()).await;
    assert_all_gone(&tree).await;
}

#[tokio::test]
async fn egress_ready_trusted_port_ok_neighbor_denied() {
    let Some(policy) = bwrap_policy() else { return };
    let bridge = bridge_binary();
    assert!(
        Path::new("/usr/bin/python3").is_file(),
        "egress test needs /usr/bin/python3 inside the sandbox"
    );
    let fx = Fixture::new();
    let trusted = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("trusted listener");
    let neighbor = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("neighbor listener");
    let trusted_addr: SocketAddr = trusted.local_addr().expect("addr");
    let neighbor_addr: SocketAddr = neighbor.local_addr().expect("addr");
    let egress_sock = fx.sock_dir.join("egress.sock");
    let proxy = spawn_egress_proxy(
        &egress_sock,
        EgressPolicy::new().with_trusted_upstream(trusted_addr),
        Arc::new(SystemDnsResolver),
    )
    .await
    .expect("spawn egress proxy");

    let script = r#"
import os, socket, sys
proxy = "http://127.0.0.1:3128"
for key in ("HTTPS_PROXY", "HTTP_PROXY"):
    assert os.environ[key] == proxy, (key, os.environ.get(key))
def status(target):
    s = socket.create_connection(("127.0.0.1", 3128), 5)
    s.sendall(f"CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n".encode())
    line = s.recv(4096).decode().split("\r\n")[0]
    s.close()
    return line.split(" ")[1]
print("TRUSTED", status(sys.argv[1]))
print("NEIGHBOR", status(sys.argv[2]))
"#;
    let spec = fx
        .spec()
        .with_network_mode(NetworkMode::EgressProxy {
            egress_sock_path: egress_sock.clone(),
        })
        .with_egress_forwarder(&bridge);
    let contained = launch_contained(
        &policy,
        &spec,
        "/usr/bin/python3",
        &[
            "-c",
            script,
            &trusted_addr.to_string(),
            &neighbor_addr.to_string(),
        ],
        SpawnIo::piped(),
    )
    .expect("launch with forwarder");
    let output = within("python exit", contained.child.wait_with_output())
        .await
        .expect("wait");
    let out = stdout_of(&output);
    assert!(out.contains("TRUSTED 200"), "{out}");
    assert!(out.contains("NEIGHBOR 403"), "{out}");
    proxy.shutdown().await;
}

#[tokio::test]
async fn forwarder_without_egress_proxy_is_invalid() {
    let Some(policy) = bwrap_policy() else { return };
    let fx = Fixture::new();
    let spec = fx.spec().with_egress_forwarder("/bin/true");
    let result = launch_contained(
        &policy,
        &spec,
        "/bin/true",
        &[] as &[&str],
        SpawnIo::piped(),
    );
    assert!(matches!(result, Err(ContainmentError::InvalidSpec(_))));
}

#[tokio::test]
async fn daemon_memfd_cloexec_no_fixed_fd() {
    let Some(policy) = bwrap_policy() else { return };
    let fx = Fixture::new();
    let token = seal_agent_token(TOKEN).expect("seal");
    let raw = token.as_raw_fd();
    let cloexec = |fd: &OwnedFd| {
        rustix::io::fcntl_getfd(fd)
            .expect("getfd")
            .contains(rustix::io::FdFlags::CLOEXEC)
    };
    assert!(
        cloexec(&token),
        "sealed token must be CLOEXEC in the daemon"
    );
    let seals = rustix::fs::fcntl_get_seals(&token).expect("seals");
    assert!(seals.contains(rustix::fs::SealFlags::WRITE | rustix::fs::SealFlags::SEAL));

    let spec = fx.spec().with_agent_token_fd(token);
    for _ in 0..2 {
        let out = stdout_of(
            &run_sh(&policy, &spec, "printf '%s' \"$AKORT_AGENT_TOKEN\"")
                .await
                .expect("launch"),
        );
        assert_eq!(out, TOKEN, "repeat launches must each read from offset 0");
    }
    let held = spec.agent_token_fd.as_ref().expect("fd kept");
    assert_eq!(
        held.as_raw_fd(),
        raw,
        "launch must not move the daemon copy"
    );
    assert!(
        cloexec(held),
        "daemon copy must stay CLOEXEC after launches"
    );
}

// --- gateway-backed initialize through the real bridge ---

async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str) -> u64 {
    let agent_id = agent_id.to_owned();
    daemon
        .host(move |tx| {
            tx.remove::<v1::Pin>(&agent_id);
            let generation = next_pin_generation(tx, &agent_id, 1)?;
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &agent_id, generation)),
                agent_id: agent_id.clone(),
                generation,
                ..Default::default()
            });
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent_id, 0)),
                parent_id: None,
                thread_id: format!("thread-{agent_id}"),
                title: agent_id.clone(),
                role_key: "implementer".into(),
                state: Some(v1::AgentState::Running as i32),
                overlay: None,
                pin_ref: None,
                stage_ref: None,
                child_count: 0,
                wave_id: None,
                execution_environment_id: ids::ENV_LOCAL.into(),
            });
            tx.internal().agents.insert(
                agent_id.clone(),
                akort_daemon_kernel::state::AgentMeta {
                    mission_id: ids::MISSION_LIVE.to_owned(),
                    turn_id: format!("turn-{agent_id}"),
                    ..Default::default()
                },
            );
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("insert agent")
}

#[tokio::test]
async fn mcp_initialize_authenticated_inside_bwrap() {
    let Some(policy) = bwrap_policy() else { return };
    let bridge = bridge_binary();
    let fx = Fixture::new();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&fx.state_dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let gateway = McpGateway::new(
        daemon.clone(),
        akort_daemon_mcp::mcp::McpTokenAuthority::new().expect("authority"),
        akort_daemon_mcp::mcp::ExternalMcpPool::new(),
    );
    let pin_generation = ensure_agent(&daemon, AGENT_ID).await;
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(ids::MISSION_LIVE)
            .expect("mission")
            .owner_epoch
    });
    let bearer = gateway
        .authority()
        .mint_agent_token(
            gateway.daemon(),
            MintTokenSpec {
                agent_id: AGENT_ID.into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch,
                pin_generation,
            },
        )
        .await
        .expect("mint")
        .bearer()
        .to_owned();

    let (mcp_sock, listener) = bind_agent_mcp_uds(&fx.state_dir, AGENT_ID)
        .await
        .expect("bind mcp.sock");
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve_mcp_uds_with_shutdown(
        listener,
        gateway.clone(),
        async move {
            let _ = stop_rx.wait_for(|v| *v).await;
        },
    ));

    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;

    // Without a bearer the gateway refuses initialize.
    let status = within("unauthenticated initialize", async {
        let stream = UnixStream::connect(&mcp_sock).await.expect("connect");
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .expect("handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let request = http::Request::post("/mcp")
            .header("host", "akortd.local")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(initialize)))
            .expect("request");
        let response = sender.send_request(request).await.expect("send");
        let status = response.status().as_u16();
        let _ = response.into_body().collect().await;
        status
    })
    .await;
    assert!(
        status == 401 || status == 403,
        "unauthenticated initialize: {status}"
    );

    // Inside bwrap the bridge picks the minted bearer up from the token fd.
    let spec = fx
        .spec()
        .with_mcp_sock_path(&mcp_sock)
        .with_allowed_ro_path(&bridge)
        .with_agent_token_fd(seal_agent_token(&bearer).expect("seal"));
    let mcp_sock_arg = mcp_sock.to_string_lossy().into_owned();
    let mut contained = launch_contained(
        &policy,
        &spec,
        &bridge,
        &["stdio", mcp_sock_arg.as_str()],
        SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
        },
    )
    .expect("launch bridge");
    let mut stdin = contained.child.stdin.take().expect("stdin");
    let stdout = contained.child.stdout.take().expect("stdout");
    stdin.write_all(initialize.as_bytes()).await.expect("write");
    stdin.write_all(b"\n").await.expect("write newline");
    let mut lines = BufReader::new(stdout).lines();
    let mut stderr = contained.child.stderr.take().expect("stderr");
    let Some(reply) = within("bridge reply", lines.next_line())
        .await
        .expect("read")
    else {
        let mut text = String::new();
        let _ = tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut text).await;
        panic!("bridge closed stdout without a reply; stderr: {text}");
    };
    let reply: serde_json::Value = serde_json::from_str(&reply).expect("json reply");
    assert_eq!(reply["id"], 1, "{reply}");
    assert!(
        reply.get("result").is_some(),
        "authenticated initialize failed: {reply}"
    );
    drop(stdin);
    contained.kill_process_group();
    let _ = within("bridge exit", contained.child.wait()).await;
    let _ = stop_tx.send(true);
    let _ = server.await;
}
