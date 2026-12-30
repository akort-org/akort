use akort_daemon_kernel::ipc;

#[test]
fn windows_pipe_name_and_sddl_bind_only_well_formed_sids() {
    let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
    assert_eq!(
        ipc::windows_pipe_name_for_sid(sid).expect("pipe name"),
        format!(r"\\.\pipe\akortd-{sid}")
    );
    assert_eq!(
        ipc::windows_pipe_sddl_for_sid(sid).expect("sddl"),
        format!("D:P(A;;GA;;;{sid})")
    );
    let client = akort_client::BackendMode::local_named_pipe_for_sid(sid).expect("client pipe");
    assert_eq!(
        client,
        akort_client::BackendMode::NamedPipe {
            name: ipc::windows_pipe_name_for_sid(sid).unwrap()
        },
        "client and daemon derive the same per-user pipe"
    );
    for bad in [
        "",
        "S-",
        "S-1-5-",
        "S-1--5",
        "s-1-5-21",
        "1-5-21",
        "S-1-5-21;GA",
        "S-1-5)(A;;GA;;;WD",
        r"S-1-5\..\x",
        "S-1-5 ",
        "WD",
        "S-2-5-21",
        "S-1-05-21",
        "S-1-5",
        "S-1-5-4294967296",
        "S-1-4294967296-1",
        "S-1-281474976710656-1",
        "S-1-0x5-21-1",
        "S-1-0x1234-1",
        "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16",
    ] {
        assert!(ipc::windows_pipe_name_for_sid(bad).is_err(), "{bad:?}");
        assert!(ipc::windows_pipe_sddl_for_sid(bad).is_err(), "{bad:?}");
        assert!(
            akort_client::BackendMode::local_named_pipe_for_sid(bad).is_err(),
            "{bad:?}"
        );
    }
    for good in [
        "S-1-5-21-3623811015-3361044348-30300820-1013",
        "S-1-0x000100000000-1",
    ] {
        assert!(ipc::windows_pipe_name_for_sid(good).is_ok(), "{good:?}");
        assert!(
            akort_client::BackendMode::local_named_pipe_for_sid(good).is_ok(),
            "{good:?}"
        );
    }
}

#[test]
fn client_backend_parse_accepts_local_pipes_and_rejects_remote_unc() {
    let expected = akort_client::BackendMode::NamedPipe {
        name: r"\\.\pipe\akortd-S-1-5-21-1".into(),
    };
    for flag in [
        "npipe://akortd-S-1-5-21-1",
        r"\\.\pipe\akortd-S-1-5-21-1",
        r"npipe://\\.\pipe\akortd-S-1-5-21-1",
    ] {
        assert_eq!(
            akort_client::BackendMode::parse(flag).expect(flag),
            expected,
            "{flag}"
        );
    }
    for remote in [
        r"\\otherhost\pipe\akortd",
        r"npipe://\\otherhost\pipe\akortd",
        "npipe:////otherhost/pipe/akortd",
        r"\\otherhost\pipe\akortd-S-1-5-21-1",
        "npipe://../akortd",
        "npipe://",
        "npipe://akortd-owner",
        r"\\.\pipe\akortd-S-1-0x5-1",
        r"\\.\pipe\akortd-S-2-5-21",
        "npipe://akortd-S-1-4294967296-1",
    ] {
        assert!(
            akort_client::BackendMode::parse(remote).is_err(),
            "{remote} must be refused"
        );
    }
}

#[cfg(unix)]
mod unix {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command as Process, Stdio};
    use std::sync::Arc;
    use std::time::Duration;

    use akort_daemon_authz::authz;
    use akort_daemon_authz::mcp_error::McpError;
    use akort_daemon_kernel::error::DaemonError;
    use akort_daemon_kernel::identity::Actor;
    use akort_daemon_kernel::ipc;
    use akort_daemon_mcp::mcp::tools::list_configured_tools_for_actor;
    use akort_daemon_mcp::mcp::{
        ExternalMcpPool, McpGateway, McpTokenAuthority, bind_mcp_uds, dispatch_builtin_tool,
        serve_mcp_uds_with_shutdown,
    };
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
    use akort_daemon_runtime::fixture::ids;
    use akort_daemon_runtime::server::{ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER};
    use akort_proto::v1;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper_util::rt::TokioIo;
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;
    use tonic::Code;
    use tonic::metadata::MetadataValue;
    use tonic::transport::Channel;

    use crate::common::{clock, count, issue, local, phase, rid};

    mod desktop_attach;

    const READY_DEADLINE: Duration = Duration::from_secs(60);
    const OWNER_DEVICE: &str = "desktop-local";
    const AGENT_ID: &str = "agent-w001";
    const AGENT_BEARER: &str = "akort-agent:tok-ipc-w1:0123456789abcdef0123456789abcdef";

    /// A state dir short enough for `SUN_LEN`, removed on drop.
    struct ShortDir(PathBuf);

    impl ShortDir {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let path = PathBuf::from("/tmp").join(format!("ak-ipc-{}", &id[id.len() - 8..]));
            std::fs::create_dir_all(&path).expect("create short dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ShortDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    fn pending_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read state dir")
            .filter_map(|entry| entry.expect("entry").file_name().into_string().ok())
            .filter(|name| name.starts_with(".bridge.token.pending."))
            .collect()
    }

    async fn uds_channel(socket: &Path) -> Channel {
        let socket = socket.to_path_buf();
        tonic::transport::Endpoint::try_from("http://[::]:50051")
            .expect("endpoint")
            .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                let socket = socket.clone();
                async move {
                    let stream = tokio::net::UnixStream::connect(socket).await?;
                    Ok::<_, std::io::Error>(TokioIo::new(stream))
                }
            }))
            .await
            .expect("connect uds")
    }

    fn owner<T>(daemon: &AkortDaemon, value: T) -> tonic::Request<T> {
        let mut request = bearer(daemon.owner_session_token(), value);
        let metadata = request.metadata_mut();
        metadata.insert(ACTOR_HEADER, MetadataValue::from_static("owner"));
        metadata.insert(DEVICE_HEADER, MetadataValue::from_static(OWNER_DEVICE));
        request
    }

    fn bearer<T>(credential: &str, value: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(value);
        request.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(credential).expect("credential header"),
        );
        request
    }

    fn command_meta(request_id: &str, device_id: &str) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: request_id.to_owned(),
            target: Some(local()),
            expected_revision: 0,
            device_id: device_id.to_owned(),
        })
    }

    fn mint(
        request_id: &str,
        profile_id: &str,
        ttl_secs: Option<u32>,
    ) -> v1::MintBridgeTokenRequest {
        v1::MintBridgeTokenRequest {
            meta: command_meta(request_id, OWNER_DEVICE),
            profile_id: profile_id.to_owned(),
            ttl_secs,
        }
    }

    fn revoke(request_id: &str, device_id: &str, token_id: &str) -> v1::RevokeBridgeTokenRequest {
        v1::RevokeBridgeTokenRequest {
            meta: command_meta(request_id, device_id),
            token_id: token_id.to_owned(),
        }
    }

    fn bind_tab(device_id: &str) -> v1::BindTabRequest {
        v1::BindTabRequest {
            meta: command_meta(&rid(), device_id),
            binding: Some(v1::BrowserTabBinding {
                mission_id: ids::MISSION_LIVE.into(),
                profile_id: "default".into(),
                tab_id: "tab-1".into(),
                origin: "https://example.com".into(),
                attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
                external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
                ..Default::default()
            }),
        }
    }

    fn denied<T: std::fmt::Debug>(result: Result<tonic::Response<T>, tonic::Status>, what: &str) {
        let status = result.expect_err(what);
        assert_eq!(status.code(), Code::PermissionDenied, "{what}: {status:?}");
    }

    /// Reached the handler: whatever it answered, authn and the S3 gate let the caller through.
    fn reached<T>(
        result: Result<tonic::Response<T>, tonic::Status>,
        what: &str,
    ) -> Result<T, Code> {
        result.map(tonic::Response::into_inner).map_err(|status| {
            assert!(
                !matches!(
                    status.code(),
                    Code::PermissionDenied | Code::Unauthenticated
                ),
                "{what} must reach the handler: {status:?}"
            );
            status.code()
        })
    }

    /// A live bridge lists its tab bindings.
    fn assert_live(
        result: Result<tonic::Response<v1::ListTabBindingsResponse>, tonic::Status>,
        what: &str,
    ) {
        assert_eq!(reached(result, what).map(|_| ()), Ok(()), "{what}");
    }

    fn browser(
        channel: &Channel,
    ) -> akort_rpc::v1::browser_service_client::BrowserServiceClient<Channel> {
        akort_rpc::v1::browser_service_client::BrowserServiceClient::new(channel.clone())
    }

    fn missions(
        channel: &Channel,
    ) -> akort_rpc::v1::mission_service_client::MissionServiceClient<Channel> {
        akort_rpc::v1::mission_service_client::MissionServiceClient::new(channel.clone())
    }

    /// An in-process daemon serving the owner UDS and a loopback TCP listener at once.
    struct Rig {
        daemon: Arc<AkortDaemon>,
        uds: Channel,
        tcp: Channel,
        stops: Vec<oneshot::Sender<()>>,
        servers: Vec<JoinHandle<Result<(), DaemonError>>>,
        dir: ShortDir,
    }

    impl Rig {
        async fn start() -> Self {
            let dir = ShortDir::new();
            let daemon = AkortDaemon::open(
                DaemonConfig::new(dir.path())
                    .with_clock(clock())
                    .with_atlas_seed(),
            )
            .expect("open daemon");
            let socket = dir.path().join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE);
            let listener = akort_daemon_kernel::ipc::bind_uds(&socket)
                .await
                .expect("bind uds");
            let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback");
            let tcp_addr = tcp_listener.local_addr().expect("tcp addr");
            let (uds_stop, uds_stopped) = oneshot::channel::<()>();
            let (tcp_stop, tcp_stopped) = oneshot::channel::<()>();
            let servers = vec![
                tokio::spawn(
                    akort_daemon_runtime::server::serve_unix_listener_with_shutdown(
                        listener,
                        daemon.clone(),
                        async move {
                            let _ = uds_stopped.await;
                        },
                    ),
                ),
                tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
                    tcp_listener,
                    daemon.clone(),
                    async move {
                        let _ = tcp_stopped.await;
                    },
                )),
            ];
            let uds = uds_channel(&socket).await;
            let tcp = tonic::transport::Endpoint::from_shared(format!("http://{tcp_addr}"))
                .expect("tcp endpoint")
                .connect()
                .await
                .expect("connect loopback tcp");
            Self {
                daemon,
                uds,
                tcp,
                stops: vec![uds_stop, tcp_stop],
                servers,
                dir,
            }
        }

        fn state_dir(&self) -> &Path {
            self.dir.path()
        }

        fn bridge_file(&self) -> PathBuf {
            ipc::bridge_token_path(self.state_dir())
        }

        async fn insert_agent_token(&self) {
            let digest = authz::token_digest_hex(AGENT_BEARER);
            self.daemon
                .host(move |tx| {
                    tx.sql
                        .execute(
                            "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                             VALUES ('tok-ipc-w1', ?1, 'implementer', ?2, 1, 1, ?3, 0)",
                            rusqlite::params![AGENT_ID, ids::MISSION_LIVE, digest],
                        )
                        .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
                    Ok(())
                })
                .await
                .expect("host")
                .expect("insert agent token");
        }

        async fn mint(&self, request: v1::MintBridgeTokenRequest) -> v1::MintBridgeTokenResponse {
            browser(&self.uds)
                .mint_bridge_token(owner(&self.daemon, request))
                .await
                .expect("owner mints over UDS")
                .into_inner()
        }

        async fn revoke(&self, request: v1::RevokeBridgeTokenRequest) -> v1::Receipt {
            browser(&self.uds)
                .revoke_bridge_token(owner(&self.daemon, request))
                .await
                .expect("owner revokes over UDS")
                .into_inner()
        }

        async fn list_tabs(
            &self,
            channel: &Channel,
            credential: &str,
        ) -> Result<tonic::Response<v1::ListTabBindingsResponse>, tonic::Status> {
            browser(channel)
                .list_tab_bindings(bearer(credential, v1::ListTabBindingsRequest::default()))
                .await
        }

        fn bridge_records(&self) -> i64 {
            count(
                &self.daemon,
                "SELECT COUNT(*) FROM meta WHERE substr(key, 1, 13) = 'bridge.token.'",
            )
        }

        async fn stop(mut self) {
            for stop in self.stops.drain(..) {
                let _ = stop.send(());
            }
            for server in self.servers.drain(..) {
                server.await.expect("join server").expect("server exit");
            }
            self.daemon.shutdown();
        }
    }

    fn read_bearer(path: &Path) -> String {
        std::fs::read_to_string(path).expect("read bridge.token")
    }

    fn assert_bridge_file(path: &Path, token_id: &str) -> String {
        assert_eq!(mode(path), 0o600, "bridge.token is owner-only");
        let bearer = read_bearer(path);
        let secret = bearer
            .strip_prefix(&format!("{}{token_id}:", authz::BRIDGE_TOKEN_PREFIX))
            .unwrap_or_else(|| panic!("bridge.token names {token_id}: {bearer}"));
        assert_eq!(secret.len(), 64, "{bearer}");
        assert!(secret.bytes().all(|b| b.is_ascii_hexdigit()), "{bearer}");
        bearer
    }

    /// Inodes of every socket `pid` holds open, from `/proc/<pid>/fd`.
    #[cfg(target_os = "linux")]
    fn socket_inodes(pid: u32) -> std::collections::HashSet<u64> {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .expect("read /proc/<pid>/fd")
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter_map(|target| {
                target
                    .to_str()?
                    .strip_prefix("socket:[")?
                    .strip_suffix(']')?
                    .parse()
                    .ok()
            })
            .collect()
    }

    /// Socket inodes `pid` holds that the kernel lists as TCP/TCP6 LISTEN (state `0A`).
    #[cfg(target_os = "linux")]
    fn tcp_listeners_of(pid: u32) -> Vec<u64> {
        let held = socket_inodes(pid);
        let mut listening = Vec::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.get(3) == Some(&"0A")
                    && let Some(inode) = cols.get(9).and_then(|inode| inode.parse::<u64>().ok())
                    && held.contains(&inode)
                {
                    listening.push(inode);
                }
            }
        }
        listening
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn akortd_defaults_to_owner_only_uds_without_tcp() {
        let dir = ShortDir::new();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("loosen state dir");
        let mut child = KillOnDrop(
            Process::new(env!("CARGO_BIN_EXE_akortd"))
                .env_remove("AKORT_COORD_URL")
                .env("RUST_LOG", "warn")
                .arg("--state-dir")
                .arg(dir.path())
                .arg("--seed-atlas")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn akortd"),
        );
        let stdout = child.0.stdout.take().expect("stdout");
        let stderr = child.0.stderr.take().expect("stderr");
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("akortd: {line}");
            }
        });
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            let mut tx = Some(tx);
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                eprintln!("akortd out: {line}");
                if line.starts_with("akortd ready environment=")
                    && let Some(tx) = tx.take()
                {
                    let _ = tx.send(line);
                }
            }
        });
        let ready = tokio::time::timeout(READY_DEADLINE, rx)
            .await
            .expect("akortd ready in time")
            .expect("akortd exited before ready");

        let socket = dir.path().join("akortd.sock");
        let fields: Vec<&str> = ready.split_whitespace().collect();
        assert!(
            fields.contains(&format!("socket={}", socket.display()).as_str()),
            "{ready}"
        );
        assert!(
            !fields.iter().any(|field| field.starts_with("listen=")),
            "no TCP listener without --listen: {ready}"
        );
        assert!(
            child.0.try_wait().is_ok_and(|status| status.is_none()),
            "akortd is still running after its ready line"
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
            let probe_inode = std::fs::metadata(format!("/proc/self/fd/{}", probe.as_raw_fd()))
                .expect("probe socket metadata")
                .ino();
            assert!(
                tcp_listeners_of(std::process::id()).contains(&probe_inode),
                "positive control: the /proc scan sees this test's own TCP listener"
            );
            drop(probe);
            assert!(
                !tcp_listeners_of(std::process::id()).contains(&probe_inode),
                "a closed listener leaves the /proc scan"
            );
            let child_pid = child.0.id();
            assert!(
                !socket_inodes(child_pid).is_empty(),
                "the /proc scan sees akortd's sockets"
            );
            assert_eq!(
                tcp_listeners_of(child_pid),
                Vec::<u64>::new(),
                "akortd holds no listening TCP socket in the kernel"
            );
        }

        let token = dir
            .path()
            .join(akort_daemon_kernel::ipc::SESSION_TOKEN_FILE);
        assert!(
            std::fs::symlink_metadata(&socket)
                .expect("socket metadata")
                .file_type()
                .is_socket()
        );
        assert_eq!(mode(dir.path()), 0o700, "state dir");
        assert_eq!(mode(&socket), 0o600, "akortd.sock");
        assert_eq!(mode(&token), 0o600, "session.token");

        let backend = akort_client::BackendMode::local_ipc(dir.path()).expect("local ipc mode");
        assert_eq!(
            backend,
            akort_client::BackendMode::Unix {
                path: socket.clone()
            }
        );
        let connected = backend
            .connect_with_token_file(None, "owner", OWNER_DEVICE)
            .await
            .expect("akort-client connects over UDS with the sibling session.token");
        let listed = connected
            .client
            .list_missions(v1::ListMissionsRequest::default())
            .await
            .expect("authenticated owner RPC over UDS");
        assert!(!listed.rows.is_empty(), "seeded missions visible");

        let anonymous = akort_client::connect_with_auth(
            akort_client::BackendMode::Unix {
                path: socket.clone(),
            },
            None,
        )
        .await
        .expect("connect without auth")
        .client
        .list_missions(v1::ListMissionsRequest::default())
        .await;
        assert!(anonymous.is_err(), "UDS still requires the session token");

        drop(connected);
        assert!(
            child.0.try_wait().is_ok_and(|status| status.is_none()),
            "akortd stayed up while serving"
        );
        child.0.kill().expect("kill akortd");
        let status = child.0.wait().expect("reap akortd");
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9),
            "{status:?}"
        );
    }

    #[tokio::test]
    async fn bind_local_uds_replaces_stale_and_refuses_live_or_foreign_paths() {
        let root = ShortDir::new();
        let dir = root.path().join("s");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let sock = dir.join("akortd.sock");
        let is_socket = |path: &Path| {
            std::fs::symlink_metadata(path)
                .expect("metadata")
                .file_type()
                .is_socket()
        };

        let live = ipc::bind_local_uds(&sock).await.expect("fresh bind");
        assert_eq!(mode(&dir), 0o700, "parent tightened to 0700");
        assert_eq!(mode(&sock), 0o600);
        assert!(
            ipc::bind_local_uds(&sock).await.is_err(),
            "a live socket is never replaced"
        );
        tokio::net::UnixStream::connect(&sock)
            .await
            .expect("the original listener still owns the path");
        drop(live);

        assert!(
            is_socket(&sock),
            "dropping the listener leaves a stale socket"
        );
        assert!(tokio::net::UnixStream::connect(&sock).await.is_err());
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666)).expect("chmod");
        let rebound = ipc::bind_local_uds(&sock)
            .await
            .expect("stale socket replaced");
        assert!(is_socket(&sock));
        assert_eq!(mode(&sock), 0o600, "replacement is re-secured");
        tokio::net::UnixStream::connect(&sock)
            .await
            .expect("replacement accepts");
        drop(rebound);

        std::fs::remove_file(&sock).expect("rm");
        std::fs::write(&sock, b"not a socket").expect("write squatter");
        assert!(
            ipc::bind_local_uds(&sock).await.is_err(),
            "a regular file is refused"
        );
        assert_eq!(std::fs::read(&sock).expect("read"), b"not a socket");

        std::fs::remove_file(&sock).expect("rm");
        std::fs::create_dir(&sock).expect("mkdir squatter");
        assert!(
            ipc::bind_local_uds(&sock).await.is_err(),
            "a directory is refused"
        );
        assert!(sock.is_dir());
    }

    #[tokio::test]
    async fn private_state_paths_refuse_symlinked_or_lax_state_dirs() {
        let root = ShortDir::new();
        let real = root.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        assert!(
            ipc::ensure_private_dir(&link).is_err(),
            "symlinked state dir"
        );
        assert!(
            ipc::write_private_file(&link, "session.token", b"secret").is_err(),
            "credential write through a symlinked state dir"
        );
        assert!(
            ipc::bind_local_uds(&link.join("akortd.sock"))
                .await
                .is_err(),
            "socket bind through a symlinked state dir"
        );
        assert!(
            AkortDaemon::open(DaemonConfig::new(&link)).is_err(),
            "the daemon refuses a symlinked state dir"
        );
        assert_eq!(
            std::fs::read_dir(&real).expect("read real").count(),
            0,
            "nothing lands behind the symlink"
        );

        let lax = root.path().join("lax");
        std::fs::create_dir(&lax).expect("mkdir");
        std::fs::set_permissions(&lax, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        assert!(
            ipc::bind_local_uds(&lax.join("state/akortd.sock"))
                .await
                .is_err(),
            "world-writable non-sticky ancestor"
        );
        assert!(!lax.join("state").exists());
    }

    #[tokio::test]
    async fn group_or_world_writable_state_dirs_are_refused_not_tightened() {
        let root = ShortDir::new();
        for lax in [0o770, 0o777] {
            let dir = root.path().join(format!("s{lax:o}"));
            std::fs::create_dir(&dir).expect("mkdir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(lax)).expect("chmod");
            assert!(ipc::ensure_private_dir(&dir).is_err(), "{lax:o}");
            assert!(
                ipc::write_private_file(&dir, "session.token", b"secret").is_err(),
                "{lax:o}"
            );
            assert!(
                ipc::bind_local_uds(&dir.join("akortd.sock")).await.is_err(),
                "{lax:o}"
            );
            assert!(
                AkortDaemon::open(DaemonConfig::new(&dir)).is_err(),
                "{lax:o}: the daemon refuses a shared-writable state dir"
            );
            assert_eq!(mode(&dir), lax, "{lax:o} is never silently chmod'd");
            assert_eq!(
                std::fs::read_dir(&dir).expect("read").count(),
                0,
                "{lax:o}: nothing is written into it"
            );
        }
        let readable = root.path().join("s755");
        std::fs::create_dir(&readable).expect("mkdir");
        std::fs::set_permissions(&readable, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        ipc::ensure_private_dir(&readable).expect("0755 is tightened");
        assert_eq!(mode(&readable), 0o700);
    }

    #[test]
    fn daemon_refuses_a_symlinked_state_lock_without_touching_its_target() {
        let root = ShortDir::new();
        let state = root.path().join("s");
        std::fs::create_dir(&state).expect("mkdir");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let canary = root.path().join("canary");
        std::fs::write(&canary, b"precious canary").expect("canary");
        std::os::unix::fs::symlink(&canary, state.join("akortd.lock")).expect("symlink");
        assert!(
            AkortDaemon::open(DaemonConfig::new(&state)).is_err(),
            "a planted lock symlink is refused"
        );
        assert_eq!(
            std::fs::read(&canary).expect("read canary"),
            b"precious canary",
            "the symlink target is never truncated or rewritten"
        );
        assert!(
            std::fs::symlink_metadata(state.join("akortd.lock"))
                .expect("lock link")
                .file_type()
                .is_symlink()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn interrupted_mint_recovers_the_committed_bridge_token() {
        let rig = Rig::start().await;
        let path = rig.bridge_file();
        let request = mint(&rid(), "default", None);
        let first = rig.mint(request.clone()).await;
        let bearer = assert_bridge_file(&path, &first.token_id);
        let pending = rig
            .state_dir()
            .join(format!(".bridge.token.pending.{}", first.token_id));
        let crash_before_promotion = || {
            std::fs::rename(&path, &pending).expect("unpromote the committed secret");
            assert!(!path.exists());
        };
        let assert_recovered = |what: &str| {
            assert_eq!(assert_bridge_file(&path, &first.token_id), bearer, "{what}");
            assert!(pending_files(rig.state_dir()).is_empty(), "{what}");
            assert_eq!(rig.bridge_records(), 1, "{what}: no new token minted");
        };

        crash_before_promotion();
        let conflict = rig
            .mint(v1::MintBridgeTokenRequest {
                profile_id: "other".into(),
                ..request.clone()
            })
            .await;
        let receipt = conflict.receipt.expect("conflict receipt");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected, "{receipt:?}");
        assert_eq!(issue(&receipt), Some(v1::IssueCode::IdempotencyConflict));
        assert_recovered("a rejected mint promotes the committed secret");
        assert_live(rig.list_tabs(&rig.uds, &bearer).await, "recovered bridge");

        crash_before_promotion();
        ipc::write_private_file(
            rig.state_dir(),
            ".bridge.token.pending.uncommitted",
            b"akort-bridge:uncommitted:00",
        )
        .expect("stray pending secret");
        let replay = rig.mint(request.clone()).await;
        assert_eq!(
            replay, first,
            "an exact replay returns the original response"
        );
        assert_recovered("a replay promotes the committed secret and sweeps strays");

        crash_before_promotion();
        let invalid = browser(&rig.uds)
            .mint_bridge_token(owner(&rig.daemon, mint(&rid(), "", None)))
            .await;
        assert!(
            !matches!(&invalid, Ok(response) if !response.get_ref().token_id.is_empty()),
            "an invalid mint mints nothing: {invalid:?}"
        );
        assert_recovered("an invalid mint promotes the committed secret");
        assert_live(rig.list_tabs(&rig.uds, &bearer).await, "still live");

        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bridge_mint_and_revoke_are_owner_only_and_replay_receipts() {
        let rig = Rig::start().await;
        let path = rig.bridge_file();

        let first_request = mint(&rid(), "default", Some(3600));
        let first = rig.mint(first_request.clone()).await;
        let receipt = first.receipt.clone().expect("receipt");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        assert!(!first.token_id.is_empty());
        assert_eq!(first.token_path, path.display().to_string());
        assert!(first.expires_at.is_some());
        let first_bearer = assert_bridge_file(&path, &first.token_id);
        assert!(pending_files(rig.state_dir()).is_empty());
        assert_eq!(rig.bridge_records(), 1);

        let replay = rig.mint(first_request.clone()).await;
        assert_eq!(
            replay, first,
            "F435: an exact replay returns the original response"
        );
        assert_eq!(
            read_bearer(&path),
            first_bearer,
            "replay never rewrites bridge.token"
        );
        assert_eq!(mode(&path), 0o600);
        assert!(
            pending_files(rig.state_dir()).is_empty(),
            "replay sweeps its fresh secret"
        );
        assert_eq!(rig.bridge_records(), 1, "replay mints no second token");

        for conflicting in [
            v1::MintBridgeTokenRequest {
                profile_id: "other".into(),
                ..first_request.clone()
            },
            v1::MintBridgeTokenRequest {
                ttl_secs: Some(7200),
                ..first_request.clone()
            },
        ] {
            let conflict = rig.mint(conflicting).await;
            let receipt = conflict.receipt.expect("conflict receipt");
            assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected, "{receipt:?}");
            assert_eq!(issue(&receipt), Some(v1::IssueCode::IdempotencyConflict));
            assert!(conflict.token_id.is_empty() && conflict.token_path.is_empty());
            assert!(conflict.expires_at.is_none());
            assert_eq!(read_bearer(&path), first_bearer);
            assert!(pending_files(rig.state_dir()).is_empty());
            assert_eq!(rig.bridge_records(), 1);
        }

        rig.insert_agent_token().await;
        let agent_device = authz::agent_device_id(AGENT_ID);
        let bridge_device = authz::bridge_device_id(&first.token_id);
        for (credential, device) in [
            (AGENT_BEARER, &agent_device),
            (&*first_bearer, &bridge_device),
        ] {
            let mut forged = mint(&rid(), "default", None);
            forged.meta = command_meta(&rid(), device);
            denied(
                browser(&rig.uds)
                    .mint_bridge_token(bearer(credential, forged))
                    .await,
                "non-owner MintBridgeToken",
            );
            denied(
                browser(&rig.uds)
                    .revoke_bridge_token(bearer(
                        credential,
                        revoke(&rid(), device, &first.token_id),
                    ))
                    .await,
                "non-owner RevokeBridgeToken",
            );
            assert_eq!(
                read_bearer(&path),
                first_bearer,
                "denied callers never touch bridge.token"
            );
            assert!(pending_files(rig.state_dir()).is_empty());
        }
        assert_live(
            rig.list_tabs(&rig.uds, &first_bearer).await,
            "first bridge still live",
        );

        let second = rig.mint(mint(&rid(), "default", None)).await;
        assert_eq!(
            phase(second.receipt.as_ref().expect("receipt")),
            v1::ReceiptPhase::Completed
        );
        assert_ne!(second.token_id, first.token_id);
        let second_bearer = assert_bridge_file(&path, &second.token_id);
        assert_ne!(second_bearer, first_bearer);
        assert_eq!(rig.bridge_records(), 2);
        denied(
            rig.list_tabs(&rig.uds, &first_bearer).await,
            "superseded bridge token",
        );
        assert_live(
            rig.list_tabs(&rig.uds, &second_bearer).await,
            "new bridge token",
        );

        let unknown = rig
            .revoke(revoke(&rid(), OWNER_DEVICE, "no-such-token"))
            .await;
        assert_eq!(phase(&unknown), v1::ReceiptPhase::Rejected, "{unknown:?}");
        assert_eq!(issue(&unknown), Some(v1::IssueCode::NotFound));

        let revoke_request = revoke(&rid(), OWNER_DEVICE, &second.token_id);
        let revoked = rig.revoke(revoke_request.clone()).await;
        assert_eq!(phase(&revoked), v1::ReceiptPhase::Completed, "{revoked:?}");
        let replayed = rig.revoke(revoke_request).await;
        assert_eq!(replayed, revoked, "revoke replays its receipt");
        denied(
            rig.list_tabs(&rig.uds, &second_bearer).await,
            "revoked bridge token",
        );
        assert!(pending_files(rig.state_dir()).is_empty());

        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bridge_credential_reaches_only_local_browser_rpcs() {
        let rig = Rig::start().await;
        let minted = rig.mint(mint(&rid(), "default", None)).await;
        let token = assert_bridge_file(&rig.bridge_file(), &minted.token_id);
        let device = authz::bridge_device_id(&minted.token_id);
        let uds = &rig.uds;

        assert_live(rig.list_tabs(uds, &token).await, "ListTabBindings");
        let mut live_bind = bind_tab(&device);
        if let Some(binding) = live_bind.binding.as_mut() {
            binding.actor_id = AGENT_ID.into();
            binding.frame_id = "frame-0".into();
            binding.document_id = "doc-1".into();
        }
        let bound = reached(
            browser(uds).bind_tab(bearer(&token, live_bind)).await,
            "BindTab",
        )
        .expect("BindTab receipt");
        assert_eq!(phase(&bound), v1::ReceiptPhase::Completed, "{bound:?}");
        let unbind = v1::UnbindTabRequest {
            meta: command_meta(&rid(), &device),
            binding_id: bound.result.as_ref().expect("binding ref").id.clone(),
        };
        let unbound = reached(
            browser(uds).unbind_tab(bearer(&token, unbind)).await,
            "UnbindTab",
        )
        .expect("UnbindTab receipt");
        assert_eq!(phase(&unbound), v1::ReceiptPhase::Completed, "{unbound:?}");
        let tool = browser(uds)
            .invoke_browser_tool(bearer(&token, v1::BrowserToolRequest::default()))
            .await;
        assert_eq!(
            reached(tool, "InvokeBrowserTool").map(|_| ()),
            Err(Code::InvalidArgument)
        );

        let mut forged = mint(&rid(), "default", None);
        forged.meta = command_meta(&rid(), &device);
        denied(
            browser(uds).mint_bridge_token(bearer(&token, forged)).await,
            "bridge MintBridgeToken",
        );
        denied(
            browser(uds)
                .revoke_bridge_token(bearer(&token, revoke(&rid(), &device, &minted.token_id)))
                .await,
            "bridge RevokeBridgeToken",
        );
        denied(
            missions(uds)
                .list_missions(bearer(&token, v1::ListMissionsRequest::default()))
                .await,
            "bridge ListMissions",
        );
        denied(
            missions(uds)
                .list_transcript(bearer(&token, v1::ListTranscriptRequest::default()))
                .await,
            "bridge ListTranscript",
        );
        denied(
            akort_rpc::v1::pr_service_client::PrServiceClient::new(uds.clone())
                .list_threads(bearer(&token, v1::ListThreadsRequest::default()))
                .await,
            "bridge ListThreads",
        );
        denied(
            akort_rpc::v1::plan_service_client::PlanServiceClient::new(uds.clone())
                .list_nodes(bearer(&token, v1::ListNodesRequest::default()))
                .await,
            "bridge ListNodes",
        );
        denied(
            akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(uds.clone())
                .list_devices(bearer(&token, v1::ListDevicesRequest::default()))
                .await,
            "bridge ListDevices",
        );
        let create = v1::CreateMissionRequest {
            meta: command_meta(&rid(), &device),
            goal: "bridge must not create missions".into(),
            ..Default::default()
        };
        denied(
            missions(uds).create_mission(bearer(&token, create)).await,
            "bridge CreateMission",
        );
        let send = v1::SendRequest {
            meta: command_meta(&rid(), &device),
            ..Default::default()
        };
        denied(
            missions(uds).send(bearer(&token, send)).await,
            "bridge Send",
        );
        let project = v1::UpsertProjectRequest {
            meta: command_meta(&rid(), &device),
            name: "bridge must not create projects".into(),
            ..Default::default()
        };
        denied(
            akort_rpc::v1::project_service_client::ProjectServiceClient::new(uds.clone())
                .upsert_project(bearer(&token, project))
                .await,
            "bridge UpsertProject",
        );
        let (_frames, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(1);
        denied(
            akort_rpc::v1::event_stream_service_client::EventStreamServiceClient::new(uds.clone())
                .sync_events(bearer(
                    &token,
                    tokio_stream::wrappers::ReceiverStream::new(rx),
                ))
                .await,
            "bridge SyncEvents",
        );

        let bridge_actor = Actor::bridge(&minted.token_id, "default");
        assert!(matches!(
            list_configured_tools_for_actor(&rig.daemon, &bridge_actor).await,
            Err(McpError::PermissionDenied(_))
        ));
        assert!(matches!(
            dispatch_builtin_tool(
                &rig.daemon,
                &bridge_actor,
                "akort.plan",
                serde_json::json!({})
            )
            .await,
            Err(McpError::PermissionDenied(_))
        ));
        let mcp_socket = rig.state_dir().join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE);
        let gateway = McpGateway::new(
            rig.daemon.clone(),
            McpTokenAuthority::new().expect("mcp authority"),
            ExternalMcpPool::new(),
        );
        let mcp_listener = bind_mcp_uds(&mcp_socket).await.expect("bind mcp uds");
        let (mcp_stop, mcp_stopped) = oneshot::channel::<()>();
        let mcp_server = tokio::spawn(serve_mcp_uds_with_shutdown(
            mcp_listener,
            gateway,
            async move {
                let _ = mcp_stopped.await;
            },
        ));
        for method in ["initialize", "tools/list", "tools/call"] {
            let status = mcp_post(&mcp_socket, &token, method).await;
            assert!(
                status == 401 || status == 403,
                "MCP {method} must refuse the bridge credential, got {status}"
            );
        }
        let _ = mcp_stop.send(());
        mcp_server.await.expect("join mcp").expect("mcp exit");

        missions(&rig.tcp)
            .list_missions(owner(&rig.daemon, v1::ListMissionsRequest::default()))
            .await
            .expect("session.token works over loopback TCP");
        denied(
            rig.list_tabs(&rig.tcp, &token).await,
            "bridge ListTabBindings over loopback TCP",
        );
        denied(
            browser(&rig.tcp)
                .bind_tab(bearer(&token, bind_tab(&device)))
                .await,
            "bridge BindTab over loopback TCP",
        );
        assert_live(
            rig.list_tabs(uds, &token).await,
            "bridge still live over UDS",
        );

        let revoked = rig
            .revoke(revoke(&rid(), OWNER_DEVICE, &minted.token_id))
            .await;
        assert_eq!(phase(&revoked), v1::ReceiptPhase::Completed, "{revoked:?}");
        denied(
            rig.list_tabs(uds, &token).await,
            "revoked bridge ListTabBindings",
        );
        denied(
            browser(uds)
                .bind_tab(bearer(&token, bind_tab(&device)))
                .await,
            "revoked bridge BindTab",
        );

        rig.stop().await;
    }

    async fn mcp_post(socket: &Path, bearer: &str, method: &str) -> u16 {
        let stream = tokio::net::UnixStream::connect(socket)
            .await
            .expect("connect mcp.sock");
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": { "name": "akort.plan", "arguments": {} },
        });
        let request = http::Request::post("/mcp")
            .header("host", "akortd.local")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {bearer}"))
            .body(Full::new(Bytes::from(body.to_string())))
            .expect("request");
        let response = sender.send_request(request).await.expect("send");
        let status = response.status().as_u16();
        let _ = response.into_body().collect().await;
        status
    }
}
