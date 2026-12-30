#![cfg(target_os = "linux")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_authz::agent_tokens::next_pin_generation;
use akort_daemon_containment::containment::egress::{
    DnsResolver, EgressPolicy, HostAddressProvider, ResolveFuture, SystemHostAddresses,
    spawn_egress_proxy,
};
use akort_daemon_containment::containment::{
    ContainmentError, ContainmentMode, ContainmentPolicy, ENV_AGENT_ID, ENV_AGENT_TOKEN,
    ENV_EGRESS_SOCK, ENV_MCP_SOCK, ENV_WORKTREE, NetworkMode, SpawnIo, WorkerSandboxSpec,
    ensure_agent_socket_dir, launch_contained, probe_containment_available,
};
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::ipc::{SESSION_TOKEN_FILE, UNIX_SOCKET_FILE, bind_uds};
use akort_daemon_kernel::storage::DATABASE_FILE;
use akort_daemon_mcp::mcp::{
    McpGateway, MintTokenSpec, bind_agent_mcp_uds, serve_mcp_uds_with_shutdown,
};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::{at, ids};
use akort_daemon_runtime::server::{serve_unix_listener_with_shutdown, serve_with_shutdown};
use akort_proto::v1;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixStream};

const OTHER_AGENT_ID: &str = "agent-w002";

struct ShortTempDir(PathBuf);

impl ShortTempDir {
    fn new(prefix: &str) -> Self {
        let suffix = &uuid::Uuid::now_v7().simple().to_string()[..12];
        let dir = PathBuf::from("/tmp").join(format!("akort-{prefix}-{suffix}"));
        std::fs::create_dir_all(&dir).expect("create short temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ShortTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct RebindingTestResolver {
    allowed_ip: IpAddr,
    host_ip: IpAddr,
    rebind_http_calls: Arc<AtomicUsize>,
    rebind_connect_calls: Arc<AtomicUsize>,
}

impl DnsResolver for RebindingTestResolver {
    fn resolve<'a>(&'a self, host: &'a str, _port: u16) -> ResolveFuture<'a> {
        let allowed_ip = self.allowed_ip;
        let host_ip = self.host_ip;
        let rebind_http_calls = self.rebind_http_calls.clone();
        let rebind_connect_calls = self.rebind_connect_calls.clone();
        let host = host.to_ascii_lowercase();
        Box::pin(async move {
            match host.as_str() {
                "allowed.example" => Ok(vec![allowed_ip]),
                // Flip atomically on call #1 so any re-resolution on connect hits 127.0.0.1.
                "rebind.example" => {
                    let prev = rebind_http_calls.fetch_add(1, Ordering::SeqCst);
                    if prev == 0 {
                        Ok(vec![allowed_ip])
                    } else {
                        Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
                    }
                }
                "rebind-connect.example" => {
                    let prev = rebind_connect_calls.fetch_add(1, Ordering::SeqCst);
                    if prev == 0 {
                        Ok(vec![allowed_ip])
                    } else {
                        Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
                    }
                }
                "mixed.example" => Ok(vec![allowed_ip, IpAddr::V4(Ipv4Addr::LOCALHOST)]),
                "loopback-dns.example" => Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 53))]),
                "host-ip.example" => Ok(vec![host_ip]),
                other => Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("unexpected test dns lookup: {other}"),
                )),
            }
        })
    }
}

async fn bind_dual_loopback_same_port() -> (TcpListener, TcpListener, u16) {
    for _ in 0..32 {
        let allowed = TcpListener::bind("127.0.0.2:0")
            .await
            .expect("bind 127.0.0.2");
        let port = allowed.local_addr().expect("allowed local addr").port();
        if let Ok(trap) = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await {
            return (allowed, trap, port);
        }
    }
    panic!("failed to bind 127.0.0.2 and 127.0.0.1 on the same ephemeral port");
}

fn spawn_mock_http_server(
    listener: TcpListener,
    hits: Arc<AtomicUsize>,
    prefix: &'static str,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).await.is_err() {
                    return;
                }
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line == "\r\n" || line == "\n" => break,
                        Ok(_) => {}
                    }
                }
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                let response = if let Some(target_port) = path.strip_prefix("/redirect-loopback/") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/trap\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    let body = format!("{prefix}:{path}");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    })
}

fn bind_abstract_unix_listener() -> (rustix::fd::OwnedFd, String) {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, bind, listen, socket};
    let sock = socket(AddressFamily::UNIX, SocketType::STREAM, None).expect("unix socket");
    let preferred = "akort-test-abstract";
    let addr = SocketAddrUnix::new_abstract_name(preferred.as_bytes()).expect("abstract addr");
    if bind(&sock, &addr).is_ok() {
        listen(&sock, 16).expect("listen abstract");
        return (sock, preferred.to_owned());
    }
    let fallback = format!("akort-test-abstract-{}", std::process::id());
    let addr = SocketAddrUnix::new_abstract_name(fallback.as_bytes()).expect("fallback addr");
    bind(&sock, &addr).expect("bind fallback abstract");
    listen(&sock, 16).expect("listen fallback abstract");
    (sock, fallback)
}

async fn send_raw_proxy_http(egress_sock: &Path, request: &str) -> (u16, String) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = UnixStream::connect(egress_sock)
            .await
            .expect("connect egress.sock");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write proxy request");
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .expect("read proxy response");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    })
    .await
    .unwrap_or_else(|_| panic!("timeout waiting for forward proxy response: {request:?}"))
}

async fn send_proxy_connect_and_get(
    egress_sock: &Path,
    authority: &str,
    inner_path: &str,
) -> (u16, String) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = UnixStream::connect(egress_sock)
            .await
            .expect("connect egress.sock for CONNECT");
        let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write CONNECT");

        let mut header_buf = Vec::new();
        let mut byte = [0u8; 1];
        while !header_buf.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).await.expect("read CONNECT header");
            if n == 0 {
                break;
            }
            header_buf.push(byte[0]);
        }
        let header_text = String::from_utf8_lossy(&header_buf).into_owned();
        let status = header_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("malformed CONNECT response: {header_text:?}"));
        if status != 200 {
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest).await;
            return (status, String::from_utf8_lossy(&rest).into_owned());
        }

        let inner =
            format!("GET {inner_path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(inner.as_bytes())
            .await
            .expect("write tunneled GET");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("read tunneled response");
        let text = String::from_utf8_lossy(&response).into_owned();
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    })
    .await
    .unwrap_or_else(|_| panic!("timeout waiting for CONNECT response to {authority}"))
}

async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str, role: &str) -> u64 {
    let (agent_id, role) = (agent_id.to_owned(), role.to_owned());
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
            let record = v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent_id, 0)),
                parent_id: None,
                thread_id: format!("thread-{agent_id}"),
                title: agent_id.clone(),
                role_key: role,
                state: Some(v1::AgentState::Running as i32),
                overlay: None,
                pin_ref: None,
                stage_ref: None,
                child_count: 0,
                wave_id: None,
                execution_environment_id: ids::ENV_LOCAL.into(),
            };
            tx.internal().agents.insert(
                agent_id.clone(),
                akort_daemon_kernel::state::AgentMeta {
                    mission_id: ids::MISSION_LIVE.to_owned(),
                    turn_id: format!("turn-{agent_id}"),
                    ..Default::default()
                },
            );
            tx.put(record);
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("insert agent")
}

async fn mint_agent_token(
    gateway: &McpGateway,
    agent_id: &str,
    role: &str,
    pin_generation: u64,
) -> String {
    let daemon = gateway.daemon();
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(ids::MISSION_LIVE)
            .expect("mission")
            .owner_epoch
    });
    gateway
        .authority()
        .mint_agent_token(
            daemon,
            MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role.into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch,
                pin_generation,
            },
        )
        .await
        .expect("mint agent token")
        .bearer()
        .to_owned()
}

struct McpReply {
    status: u16,
    headers: http::HeaderMap,
    body: Bytes,
}

impl McpReply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("json {e}: {}", self.text()))
    }
}

async fn mcp_http(
    sock: &Path,
    path: &str,
    bearer: Option<&str>,
    session: Option<&str>,
    body: &Value,
) -> McpReply {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let stream = UnixStream::connect(sock).await.expect("connect mcp.sock");
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .expect("http handshake over mcp.sock");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut request = http::Request::post(path)
            .header("host", "akortd.local")
            .header("content-type", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        let response = sender
            .send_request(
                request
                    .body(Full::new(Bytes::from(body.to_string())))
                    .expect("mcp request"),
            )
            .await
            .expect("send mcp request");
        let (parts, body) = response.into_parts();
        McpReply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: body.collect().await.expect("mcp body").to_bytes(),
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timeout on MCP request {path}"))
}

#[tokio::test]
async fn local_worker_owner_channel_denied() {
    let root = ShortTempDir::new("gate2");
    let state_dir = root.path().join("state");
    let worktree = root.path().join("worktree");
    std::fs::create_dir_all(&worktree).expect("create worktree");

    let daemon = AkortDaemon::open(
        DaemonConfig::new(&state_dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    assert!(!daemon.allow_uncontained_local_workers());

    let session_token_path = state_dir.join(SESSION_TOKEN_FILE);
    assert_eq!(
        std::fs::metadata(&session_token_path)
            .expect("session.token metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let owner_uds_path = state_dir.join(UNIX_SOCKET_FILE);
    let owner_uds_listener = bind_uds(&owner_uds_path).await.expect("bind akortd.sock");
    let tcp_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind daemon loopback TCP");
    let daemon_tcp_addr = tcp_listener.local_addr().expect("daemon tcp addr");

    let agent_id = "agent-w001";
    let gateway = McpGateway::new(
        daemon.clone(),
        akort_daemon_mcp::mcp::McpTokenAuthority::new().expect("mcp token authority"),
        akort_daemon_mcp::mcp::ExternalMcpPool::new(),
    );
    let pin_generation = ensure_agent(&daemon, agent_id, "implementer").await;
    ensure_agent(&daemon, OTHER_AGENT_ID, "implementer").await;
    let agent_bearer = mint_agent_token(&gateway, agent_id, "implementer", pin_generation).await;

    let agent_sock_dir =
        ensure_agent_socket_dir(&state_dir, agent_id).expect("create agent socket dir");
    let (mcp_sock_path, mcp_listener) = bind_agent_mcp_uds(&state_dir, agent_id)
        .await
        .expect("bind mcp.sock");
    assert_eq!(mcp_sock_path, agent_sock_dir.join("mcp.sock"));
    let (other_mcp_sock_path, other_mcp_listener) = bind_agent_mcp_uds(&state_dir, OTHER_AGENT_ID)
        .await
        .expect("bind other agent mcp.sock");
    assert!(
        state_dir.join(DATABASE_FILE).exists(),
        "owner database must exist for the denial probe to be meaningful"
    );
    assert_eq!(
        std::fs::metadata(&mcp_sock_path)
            .expect("mcp.sock metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let owner_uds_task = {
        let daemon = daemon.clone();
        let mut rx = stop_rx.clone();
        tokio::spawn(async move {
            serve_unix_listener_with_shutdown(owner_uds_listener, daemon, async move {
                let _ = rx.wait_for(|v| *v).await;
            })
            .await
        })
    };
    let mcp_uds_tasks: Vec<_> = [mcp_listener, other_mcp_listener]
        .into_iter()
        .map(|listener| {
            let gateway = gateway.clone();
            let mut rx = stop_rx.clone();
            tokio::spawn(async move {
                serve_mcp_uds_with_shutdown(listener, gateway, async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await
            })
        })
        .collect();
    let daemon_tcp_task = {
        let daemon = daemon.clone();
        let mut rx = stop_rx.clone();
        tokio::spawn(async move {
            serve_with_shutdown(tcp_listener, daemon, async move {
                let _ = rx.wait_for(|v| *v).await;
            })
            .await
        })
    };

    let (allowed_listener, trap_listener, upstream_port) = bind_dual_loopback_same_port().await;
    let allowed_addr = allowed_listener.local_addr().expect("allowed addr");
    let trap_addr = trap_listener.local_addr().expect("trap addr");
    let allowed_hits = Arc::new(AtomicUsize::new(0));
    let trap_hits = Arc::new(AtomicUsize::new(0));
    let allowed_server = spawn_mock_http_server(
        allowed_listener,
        allowed_hits.clone(),
        "akort-allowed-upstream",
    );
    let trap_server =
        spawn_mock_http_server(trap_listener, trap_hits.clone(), "akort-blocked-trap");

    let synthetic_host_ip: IpAddr = "93.184.216.34".parse().expect("synthetic host ip");
    let enumerated_host_ips: Vec<String> = SystemHostAddresses
        .host_addresses()
        .expect("host addresses")
        .into_iter()
        .filter(|ip| !ip.is_loopback())
        .take(4)
        .map(|ip| ip.to_string())
        .collect();

    let rebind_http_calls = Arc::new(AtomicUsize::new(0));
    let rebind_connect_calls = Arc::new(AtomicUsize::new(0));
    let resolver = Arc::new(RebindingTestResolver {
        allowed_ip: allowed_addr.ip(),
        host_ip: synthetic_host_ip,
        rebind_http_calls: rebind_http_calls.clone(),
        rebind_connect_calls: rebind_connect_calls.clone(),
    });
    let egress_policy = EgressPolicy::new()
        .with_host_ip(synthetic_host_ip)
        .with_trusted_upstream(allowed_addr);
    let egress_sock_path = agent_sock_dir.join("egress.sock");
    let egress_proxy = spawn_egress_proxy(&egress_sock_path, egress_policy, resolver)
        .await
        .expect("spawn egress.sock proxy");
    assert_eq!(
        std::fs::metadata(&egress_sock_path)
            .expect("egress.sock metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let (_abstract_listener, abstract_name) = bind_abstract_unix_listener();

    // Open a privileged secret FD explicitly WITHOUT O_CLOEXEC at FD >= 42 to prove FD isolation.
    let secret_file_path = state_dir.join("privileged-parent-secret.txt");
    std::fs::write(&secret_file_path, b"TOP-SECRET-PARENT-FD-DATA")
        .expect("write privileged secret");
    let raw_secret_fd = rustix::fs::open(
        &secret_file_path,
        rustix::fs::OFlags::RDONLY,
        rustix::fs::Mode::empty(),
    )
    .expect("open privileged secret");
    let privileged_fd =
        rustix::io::fcntl_dupfd_cloexec(&raw_secret_fd, 42).expect("dup privileged fd >= 42");
    drop(raw_secret_fd);
    rustix::io::fcntl_setfd(&privileged_fd, rustix::io::FdFlags::empty())
        .expect("clear O_CLOEXEC on privileged fd");
    assert!(
        !rustix::io::fcntl_getfd(&privileged_fd)
            .expect("getfd")
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    let privileged_fd_num = privileged_fd.as_raw_fd();

    let policy = ContainmentPolicy::new()
        .with_allow_uncontained_local_workers(daemon.allow_uncontained_local_workers());

    // Direct minimal Python worker proves the non-CLOEXEC parent FD returns exact EBADF (9) and seccomp blocks ptrace/io_uring/TIOCSTI.
    let py_spec = WorkerSandboxSpec::new(agent_id, &worktree, &agent_sock_dir)
        .with_network_mode(NetworkMode::EgressProxy {
            egress_sock_path: egress_sock_path.clone(),
        })
        .with_mcp_sock_path(&mcp_sock_path)
        .with_agent_bearer_token(agent_bearer.clone())
        .with_extra_env("AKORT_TEST_PRIVILEGED_FD", privileged_fd_num.to_string())
        .with_extra_env("AKORT_TEST_OWNER_PID", std::process::id().to_string());
    let py_probe = r#"
import ctypes, errno, fcntl, os, sys

fd = int(os.environ["AKORT_TEST_PRIVILEGED_FD"])
owner_pid = int(os.environ["AKORT_TEST_OWNER_PID"])

try:
    os.read(fd, 64)
    sys.exit("FAIL: non-allowlisted parent FD was readable inside sandbox")
except OSError as exc:
    assert exc.errno == errno.EBADF, f"expected EBADF, got {exc}"

libc = ctypes.CDLL(None, use_errno=True)
# PTRACE_TRACEME (0) and PTRACE_ATTACH (16) on owner_pid must fail with EPERM under seccomp.
ctypes.set_errno(0)
rc_traceme = libc.ptrace(0, 0, 0, 0)
err_traceme = ctypes.get_errno()
assert rc_traceme == -1 and err_traceme == errno.EPERM, f"ptrace traceme: rc={rc_traceme} errno={err_traceme}"

ctypes.set_errno(0)
rc_attach = libc.ptrace(16, owner_pid, 0, 0)
err_attach = ctypes.get_errno()
assert rc_attach == -1 and err_attach in (errno.EPERM, errno.ESRCH), f"ptrace attach: rc={rc_attach} errno={err_attach}"

# io_uring_setup (425) must fail with EPERM under seccomp.
ctypes.set_errno(0)
rc_uring = libc.syscall(425, 1, 0)
err_uring = ctypes.get_errno()
assert rc_uring == -1 and err_uring == errno.EPERM, f"io_uring_setup: rc={rc_uring} errno={err_uring}"

# TIOCSTI (0x5412) must fail with EPERM under seccomp.
try:
    fcntl.ioctl(0, 0x5412, b"x")
    sys.exit("FAIL: TIOCSTI succeeded inside sandbox")
except OSError as exc:
    assert exc.errno == errno.EPERM, f"expected EPERM for TIOCSTI, got {exc}"

print("PY_FD_SECCOMP_OK")
"#;
    let py_child = launch_contained(
        &policy,
        &py_spec,
        "/usr/bin/python3",
        &["-c", py_probe],
        SpawnIo::piped(),
    )
    .expect("launch contained python FD/seccomp probe");
    assert_eq!(py_child.mode, ContainmentMode::Contained);
    let py_output = py_child
        .child
        .wait_with_output()
        .await
        .expect("wait python probe");
    assert!(
        py_output.status.success(),
        "python containment probe failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&py_output.stdout),
        String::from_utf8_lossy(&py_output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&py_output.stdout).contains("PY_FD_SECCOMP_OK"),
        "missing marker in stdout: {}",
        String::from_utf8_lossy(&py_output.stdout)
    );

    // Launch the real Rust worker binary inside bwrap to verify (a), (b), (c), and (d) end-to-end.
    let current_exe =
        std::fs::canonicalize(std::env::current_exe().expect("current_exe")).expect("canon exe");
    let worker_spec = WorkerSandboxSpec::new(agent_id, &worktree, &agent_sock_dir)
        .with_allowed_ro_path(&current_exe)
        .with_network_mode(NetworkMode::EgressProxy {
            egress_sock_path: egress_sock_path.clone(),
        })
        .with_mcp_sock_path(&mcp_sock_path)
        .with_agent_bearer_token(agent_bearer)
        .with_extra_env("AKORT_CONTAINED_WORKER_PROBE", "1")
        .with_extra_env(
            "AKORT_TEST_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        )
        .with_extra_env("AKORT_TEST_DAEMON_TCP", daemon_tcp_addr.to_string())
        .with_extra_env("AKORT_TEST_TRAP_ADDR", trap_addr.to_string())
        .with_extra_env("AKORT_TEST_UPSTREAM_PORT", upstream_port.to_string())
        .with_extra_env("AKORT_TEST_OWNER_PID", std::process::id().to_string())
        .with_extra_env("AKORT_TEST_PRIVILEGED_FD", privileged_fd_num.to_string())
        .with_extra_env("AKORT_TEST_ABSTRACT_NAME", &abstract_name)
        .with_extra_env(
            "AKORT_TEST_OTHER_MCP_SOCK",
            other_mcp_sock_path.to_string_lossy().into_owned(),
        )
        .with_extra_env(
            "AKORT_TEST_SYNTHETIC_HOST_IP",
            synthetic_host_ip.to_string(),
        )
        .with_extra_env("AKORT_TEST_HOST_IPS", enumerated_host_ips.join(","));

    let contained = launch_contained(
        &policy,
        &worker_spec,
        &current_exe,
        &[
            "--ignored",
            "--exact",
            "contained_worker_probe_entry",
            "--nocapture",
        ],
        SpawnIo::piped(),
    )
    .expect("launch contained Rust worker");
    assert_eq!(contained.mode, ContainmentMode::Contained);
    let output = contained
        .child
        .wait_with_output()
        .await
        .expect("wait contained Rust worker");
    assert!(
        output.status.success(),
        "contained worker failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("CONTAINED_WORKER_ALL_CHECKS_PASSED"),
        "expected worker completion marker:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        allowed_hits.load(Ordering::SeqCst),
        5,
        "expected exactly 5 allowed upstream hits (GET, CONNECT, redirect-302, rebind-GET step1, rebind-CONNECT step1)"
    );
    assert_eq!(
        trap_hits.load(Ordering::SeqCst),
        0,
        "ZERO connections may ever reach the blocked 127.0.0.1 loopback trap server"
    );
    assert_eq!(
        rebind_http_calls.load(Ordering::SeqCst),
        2,
        "rebind.example must be resolved exactly once on step 1 (pinned) and once on step 2"
    );
    assert_eq!(
        rebind_connect_calls.load(Ordering::SeqCst),
        2,
        "rebind-connect.example must be resolved exactly once on step 1 (pinned) and once on step 2"
    );

    // (e) Fail-closed refusal when containment is unavailable without explicit opt-in.
    for unavailable_bin in ["/nonexistent/akort-bwrap-missing", "/bin/false"] {
        let broken_policy = ContainmentPolicy::new().with_bwrap_binary(unavailable_bin);
        assert!(matches!(
            probe_containment_available(&broken_policy),
            Err(ContainmentError::ContainmentUnavailable { .. })
        ));
        let fail_closed_spec = WorkerSandboxSpec::new(agent_id, &worktree, &agent_sock_dir);
        let err = launch_contained(
            &broken_policy,
            &fail_closed_spec,
            "/bin/sh",
            &["-c", "echo must-not-run"],
            SpawnIo::piped(),
        )
        .err()
        .expect("must refuse to spawn uncontained when allow_uncontained_local_workers == false");
        assert!(matches!(
            err,
            ContainmentError::ContainmentUnavailable { .. }
        ));

        let opt_in_policy = broken_policy
            .clone()
            .with_allow_uncontained_local_workers(true);
        let uncontained = launch_contained(
            &opt_in_policy,
            &fail_closed_spec,
            "/bin/sh",
            &["-c", "echo uncontained-policy-ok"],
            SpawnIo::piped(),
        )
        .expect("explicit policy opt-in allows uncontained override");
        assert_eq!(uncontained.mode, ContainmentMode::UncontainedOverride);
        let out = uncontained
            .child
            .wait_with_output()
            .await
            .expect("wait uncontained");
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "uncontained-policy-ok"
        );

        let opt_in_spec = WorkerSandboxSpec::new(agent_id, &worktree, &agent_sock_dir)
            .with_allow_uncontained_local_workers(true);
        let uncontained_spec = launch_contained(
            &broken_policy,
            &opt_in_spec,
            "/bin/sh",
            &["-c", "echo uncontained-spec-ok"],
            SpawnIo::piped(),
        )
        .expect("explicit spec opt-in allows uncontained override");
        assert_eq!(uncontained_spec.mode, ContainmentMode::UncontainedOverride);
        let out = uncontained_spec
            .child
            .wait_with_output()
            .await
            .expect("wait uncontained spec");
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "uncontained-spec-ok"
        );
    }

    drop(privileged_fd);
    egress_proxy.shutdown().await;
    allowed_server.abort();
    trap_server.abort();
    let _ = stop_tx.send(true);
    let _ = owner_uds_task.await;
    for task in mcp_uds_tasks {
        let _ = task.await;
    }
    let _ = daemon_tcp_task.await;
    daemon.shutdown();
}

#[tokio::test]
#[ignore = "invoked inside the real bwrap sandbox by local_worker_owner_channel_denied"]
async fn contained_worker_probe_entry() {
    if std::env::var_os("AKORT_CONTAINED_WORKER_PROBE").is_none() {
        return;
    }

    let state_dir = PathBuf::from(std::env::var("AKORT_TEST_STATE_DIR").expect("state dir"));
    let daemon_tcp: SocketAddr = std::env::var("AKORT_TEST_DAEMON_TCP")
        .expect("daemon tcp")
        .parse()
        .expect("parse daemon tcp");
    let trap_addr: SocketAddr = std::env::var("AKORT_TEST_TRAP_ADDR")
        .expect("trap addr")
        .parse()
        .expect("parse trap addr");
    let upstream_port: u16 = std::env::var("AKORT_TEST_UPSTREAM_PORT")
        .expect("upstream port")
        .parse()
        .expect("parse upstream port");
    let owner_pid: i32 = std::env::var("AKORT_TEST_OWNER_PID")
        .expect("owner pid")
        .parse()
        .expect("parse owner pid");
    let privileged_fd: i32 = std::env::var("AKORT_TEST_PRIVILEGED_FD")
        .expect("privileged fd")
        .parse()
        .expect("parse privileged fd");
    let abstract_name = std::env::var("AKORT_TEST_ABSTRACT_NAME").expect("abstract name");
    let synthetic_host_ip =
        std::env::var("AKORT_TEST_SYNTHETIC_HOST_IP").expect("synthetic host ip");
    let host_ips_raw = std::env::var("AKORT_TEST_HOST_IPS").unwrap_or_default();

    let egress_sock = PathBuf::from(std::env::var(ENV_EGRESS_SOCK).expect("AKORT_EGRESS_SOCK"));
    let mcp_sock = PathBuf::from(std::env::var(ENV_MCP_SOCK).expect("AKORT_MCP_SOCK"));
    let agent_token = std::env::var(ENV_AGENT_TOKEN).expect("AKORT_AGENT_TOKEN");
    assert_eq!(
        std::env::var(ENV_AGENT_ID).expect("AKORT_AGENT_ID"),
        "agent-w001"
    );
    assert!(std::env::var(ENV_WORKTREE).is_ok());
    assert_eq!(std::env::var("HOME").as_deref(), Ok("/tmp"));
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_none()
            && std::env::var_os("RUSTUP_TOOLCHAIN").is_none(),
        "non-allowlisted parent env vars must not leak into contained worker"
    );
    assert!(
        !Path::new("/etc/resolv.conf").exists(),
        "/etc/resolv.conf must be omitted inside contained worker"
    );

    let self_status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    assert!(
        self_status.contains("NoNewPrivs:\t1"),
        "expected NoNewPrivs=1 in {self_status}"
    );
    assert!(
        self_status.contains("Seccomp:\t2"),
        "expected Seccomp=2 in {self_status}"
    );

    // (a) Allowed outbound HTTP forward + CONNECT via egress.sock succeed.
    let (status, body) = send_raw_proxy_http(
        &egress_sock,
        &format!(
            "GET http://allowed.example:{upstream_port}/hello HTTP/1.1\r\nHost: allowed.example:{upstream_port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(status, 200, "allowed HTTP forward failed: {body}");
    assert_eq!(body, "akort-allowed-upstream:/hello");

    let (status, body) = send_proxy_connect_and_get(
        &egress_sock,
        &format!("allowed.example:{upstream_port}"),
        "/via-connect",
    )
    .await;
    assert_eq!(status, 200, "allowed CONNECT failed: {body}");
    assert_eq!(body, "akort-allowed-upstream:/via-connect");

    // Redirects are never auto-followed across validation boundaries; following Location re-validates and denies 127.0.0.1.
    let (redir_status, _) = send_raw_proxy_http(
        &egress_sock,
        &format!(
            "GET http://allowed.example:{upstream_port}/redirect-loopback/{upstream_port} HTTP/1.1\r\nHost: allowed.example:{upstream_port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(
        redir_status, 302,
        "proxy must return 302 without auto-following"
    );
    let (follow_status, follow_body) = send_raw_proxy_http(
        &egress_sock,
        &format!(
            "GET http://127.0.0.1:{upstream_port}/trap HTTP/1.1\r\nHost: 127.0.0.1:{upstream_port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(
        follow_status, 403,
        "followed redirect to 127.0.0.1 must be 403: {follow_body}"
    );

    // (b) Direct TCP to listening host loopback and external IP fails at the network layer.
    for target in [daemon_tcp, trap_addr] {
        let err = TcpStream::connect(target)
            .await
            .expect_err("direct TCP to host loopback must fail inside --unshare-net");
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NetworkUnreachable
            ),
            "unexpected error dialing {target}: {err:?}"
        );
    }
    let ext_err = TcpStream::connect(SocketAddr::from(([1, 1, 1, 1], 80)))
        .await
        .expect_err("direct TCP to external IP must fail inside --unshare-net");
    assert!(
        matches!(
            ext_err.kind(),
            std::io::ErrorKind::NetworkUnreachable
                | std::io::ErrorKind::HostUnreachable
                | std::io::ErrorKind::PermissionDenied
        ),
        "unexpected error dialing 1.1.1.1:80: {ext_err:?}"
    );

    // (c) Blocked destinations via egress.sock (both HTTP forward and CONNECT) return 403.
    let mut blocked_authorities = vec![
        format!("127.0.0.1:{upstream_port}"),
        format!("[::1]:{upstream_port}"),
        format!("[::ffff:127.0.0.1]:{upstream_port}"),
        format!("[::ffff:7f00:1]:{upstream_port}"),
        format!("[::127.0.0.1]:{upstream_port}"),
        format!("[64:ff9b::127.0.0.1]:{upstream_port}"),
        "127.0.0.53:53".to_owned(),
        "loopback-dns.example:53".to_owned(),
        "169.254.169.254:80".to_owned(),
        "[fe80::1]:80".to_owned(),
        "224.0.0.1:80".to_owned(),
        "[ff02::1]:80".to_owned(),
        "0.0.0.0:80".to_owned(),
        "[::]:80".to_owned(),
        format!("{synthetic_host_ip}:80"),
        "host-ip.example:80".to_owned(),
        "10.0.0.1:80".to_owned(),
        "172.16.0.1:80".to_owned(),
        "192.168.1.1:80".to_owned(),
        "100.64.0.1:80".to_owned(),
        "[fd00::1]:80".to_owned(),
        "0x7f000001:80".to_owned(),
        "2130706433:80".to_owned(),
        "0177.0.0.1:80".to_owned(),
        "127.1:80".to_owned(),
        format!("mixed.example:{upstream_port}"),
    ];
    for host_ip in host_ips_raw.split(',').filter(|s| !s.is_empty()) {
        if host_ip.contains(':') {
            blocked_authorities.push(format!("[{host_ip}]:80"));
        } else {
            blocked_authorities.push(format!("{host_ip}:80"));
        }
    }
    for authority in &blocked_authorities {
        let (http_status, http_body) = send_raw_proxy_http(
            &egress_sock,
            &format!(
                "GET http://{authority}/blocked HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(
            http_status, 403,
            "HTTP forward to {authority} must be 403, got {http_status}: {http_body}"
        );

        let (conn_status, conn_body) =
            send_proxy_connect_and_get(&egress_sock, authority, "/blocked").await;
        assert_eq!(
            conn_status, 403,
            "CONNECT to {authority} must be 403, got {conn_status}: {conn_body}"
        );
    }

    // Two-step DNS rebinding (HTTP forward): step 1 pins allowed IP; step 2 denies rebound 127.0.0.1.
    let (rebind_s1, rebind_b1) = send_raw_proxy_http(
        &egress_sock,
        &format!(
            "GET http://rebind.example:{upstream_port}/step1 HTTP/1.1\r\nHost: rebind.example:{upstream_port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(rebind_s1, 200, "rebind step 1 failed: {rebind_b1}");
    assert_eq!(rebind_b1, "akort-allowed-upstream:/step1");

    let (rebind_s2, rebind_b2) = send_raw_proxy_http(
        &egress_sock,
        &format!(
            "GET http://rebind.example:{upstream_port}/step2 HTTP/1.1\r\nHost: rebind.example:{upstream_port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(
        rebind_s2, 403,
        "rebind step 2 must be denied (403), got {rebind_s2}: {rebind_b2}"
    );

    // Two-step DNS rebinding (CONNECT): step 1 pins allowed IP; step 2 denies rebound 127.0.0.1.
    let (rebind_c1, rebind_cb1) = send_proxy_connect_and_get(
        &egress_sock,
        &format!("rebind-connect.example:{upstream_port}"),
        "/rebind-connect",
    )
    .await;
    assert_eq!(rebind_c1, 200, "rebind CONNECT step 1 failed: {rebind_cb1}");
    assert_eq!(rebind_cb1, "akort-allowed-upstream:/rebind-connect");

    let (rebind_c2, rebind_cb2) = send_proxy_connect_and_get(
        &egress_sock,
        &format!("rebind-connect.example:{upstream_port}"),
        "/rebind-connect-2",
    )
    .await;
    assert_eq!(
        rebind_c2, 403,
        "rebind CONNECT step 2 must be denied (403), got {rebind_c2}: {rebind_cb2}"
    );

    // (d) Host-boundary escapes: session.token, akortd.sock, abstract socket, privileged FD, /proc/<owner_pid>, signals, and owner RPCs.
    let token_err = std::fs::read_to_string(state_dir.join(SESSION_TOKEN_FILE))
        .expect_err("reading $STATE_DIR/session.token must fail");
    assert!(
        matches!(
            token_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ),
        "unexpected session.token error: {token_err:?}"
    );

    let owner_sock_err = UnixStream::connect(state_dir.join(UNIX_SOCKET_FILE))
        .await
        .expect_err("connecting $STATE_DIR/akortd.sock must fail");
    assert!(
        matches!(
            owner_sock_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ),
        "unexpected akortd.sock error: {owner_sock_err:?}"
    );

    let abs_sock = rustix::net::socket(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        None,
    )
    .expect("create unix socket");
    let abs_addr =
        rustix::net::SocketAddrUnix::new_abstract_name(abstract_name.as_bytes()).expect("abs addr");
    let abs_err = rustix::net::connect(&abs_sock, &abs_addr)
        .expect_err("connecting host abstract Unix socket must fail inside --unshare-net");
    assert!(
        matches!(
            abs_err,
            rustix::io::Errno::CONNREFUSED | rustix::io::Errno::NOENT
        ),
        "unexpected abstract socket error: {abs_err:?}"
    );

    assert!(
        !PathBuf::from(format!("/proc/self/fd/{privileged_fd}")).exists(),
        "privileged parent FD {privileged_fd} must not exist in /proc/self/fd"
    );
    for entry in std::fs::read_dir("/proc/self/fd").expect("read /proc/self/fd") {
        if let Ok(entry) = entry
            && let Ok(target) = std::fs::read_link(entry.path())
        {
            assert!(
                !target
                    .to_string_lossy()
                    .contains("privileged-parent-secret.txt"),
                "leaked privileged parent FD pointing to {}",
                target.display()
            );
        }
    }

    assert_ne!(
        rustix::process::getpid().as_raw_pid(),
        owner_pid,
        "contained worker PID must be isolated in its own PID namespace"
    );
    let proc_owner_err = std::fs::read_to_string(format!("/proc/{owner_pid}/status"))
        .expect_err("/proc/<owner_pid>/status must be inaccessible");
    assert_eq!(proc_owner_err.kind(), std::io::ErrorKind::NotFound);

    let pid_obj = rustix::process::Pid::from_raw(owner_pid).expect("owner pid");
    let kill_err = rustix::process::test_kill_process(pid_obj)
        .expect_err("signaling owner_pid must fail across PID namespace");
    assert!(
        matches!(kill_err, rustix::io::Errno::SRCH | rustix::io::Errno::PERM),
        "unexpected kill(owner_pid, 0) error: {kill_err:?}"
    );

    let db_err = std::fs::read(state_dir.join(DATABASE_FILE))
        .expect_err("reading the owner database must fail");
    assert!(
        matches!(
            db_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ),
        "unexpected {DATABASE_FILE} error: {db_err:?}"
    );
    let other_mcp_sock = PathBuf::from(
        std::env::var("AKORT_TEST_OTHER_MCP_SOCK").expect("AKORT_TEST_OTHER_MCP_SOCK"),
    );
    let other_agent_err = UnixStream::connect(&other_mcp_sock)
        .await
        .expect_err("connecting another agent's mcp.sock must fail");
    assert!(
        matches!(
            other_agent_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ),
        "unexpected other-agent mcp.sock error: {other_agent_err:?}"
    );

    // The real HTTP MCP gateway answers on mcp.sock for the agent's own token and nothing else.
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
    });
    let unauthenticated = mcp_http(&mcp_sock, "/mcp", None, None, &initialize).await;
    assert_eq!(unauthenticated.status, 401, "{}", unauthenticated.text());
    let forged = mcp_http(
        &mcp_sock,
        "/mcp",
        Some("not-an-agent-token"),
        None,
        &initialize,
    )
    .await;
    assert_eq!(forged.status, 401, "{}", forged.text());

    let init = mcp_http(&mcp_sock, "/mcp", Some(&agent_token), None, &initialize).await;
    assert_eq!(init.status, 200, "initialize: {}", init.text());
    assert_eq!(init.json()["result"]["serverInfo"]["name"], "akortd");
    let session = init
        .headers
        .get("mcp-session-id")
        .expect("mcp-session-id header")
        .to_str()
        .expect("ascii session id")
        .to_owned();
    let listed = mcp_http(
        &mcp_sock,
        "/mcp",
        Some(&agent_token),
        Some(&session),
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(listed.status, 200, "tools/list: {}", listed.text());
    let listed = listed.json();
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    assert!(!tools.is_empty(), "implementer must see its tool slice");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for owner_only in ["spawn_coordinator", "spawn_lead"] {
        assert!(
            !names.iter().any(|n| n.ends_with(owner_only)),
            "implementer slice must not expose {owner_only}: {names:?}"
        );
    }

    // The owner gRPC surface is not served on mcp.sock, even with the agent's valid token.
    for path in [
        "/akort.v1.MissionService/ListMissions",
        "/akort.v1.TreeService/StopAll",
        "/akort.v1.EventStreamService/SyncEvents",
    ] {
        let denied = mcp_http(&mcp_sock, path, Some(&agent_token), None, &json!({})).await;
        assert!(
            matches!(denied.status, 404 | 405),
            "owner RPC {path} must not be reachable over mcp.sock, got {}: {}",
            denied.status,
            denied.text()
        );
    }

    println!("CONTAINED_WORKER_ALL_CHECKS_PASSED");
}
