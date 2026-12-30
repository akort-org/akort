#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common;
use akort_daemon_authz::authz::{CanonicalRole, ReadScope};
use akort_daemon_authz::mcp_config::{
    ExternalMcpServerSpec, ExternalMcpTransport, MCP_SERVER_CONFIG_META_PREFIX, PoolKey,
};
use akort_daemon_authz::mcp_error::McpError;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::tokens::MAX_SECTION_BYTES;
use akort_daemon_mcp::mcp::tools::list_configured_tools_for_actor;
use akort_daemon_mcp::mcp::{
    DeltaPreambleBuilder, ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest,
    ExternalHttpResponse, ExternalMcpPool, ExternalPoolConfig, HARD_SECTION_LIMIT_BYTES,
    MAX_DELTA_PREAMBLE_BYTES, McpGateway, McpGatewayConfig, McpTokenAuthority, MintTokenSpec,
    PreambleResult, RoleInstructionContext, bind_mcp_uds, build_role_instructions,
    commit_delivered_cursors, initialize_cursors_at_head, read_cursors,
    serve_mcp_uds_with_shutdown,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::docs::hints::{DocHint, DocKind};
use akort_proto::v1;
use bytes::Bytes;
use common::{clock, owner};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

// Unix socket paths are capped near 108 bytes and the default temp dir can exceed that.
struct ShortDir(PathBuf);

impl ShortDir {
    fn new() -> Self {
        let suffix = &uuid::Uuid::now_v7().simple().to_string()[20..];
        let path = PathBuf::from("/tmp").join(format!("akgw-{suffix}"));
        std::fs::create_dir_all(&path).expect("mkdir");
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

fn open_in(dir: &ShortDir) -> Arc<AkortDaemon> {
    akort_daemon_runtime::daemon::test_support::template::open(
        akort_daemon_runtime::daemon::DaemonConfig::new(dir.path())
            .with_clock(clock())
            .with_atlas_seed(),
    )
    .expect("open seeded daemon")
}

struct Rig {
    dir: ShortDir,
    daemon: Arc<AkortDaemon>,
    gateway: Arc<McpGateway>,
    socket: PathBuf,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>>,
}

impl Rig {
    async fn start(name: &str) -> Self {
        let _ = name;
        let dir = ShortDir::new();
        let daemon = open_in(&dir);
        Self::serve(dir, daemon, ExternalMcpPool::new()).await
    }

    async fn serve(dir: ShortDir, daemon: Arc<AkortDaemon>, pool: ExternalMcpPool) -> Self {
        let authority = McpTokenAuthority::new().expect("authority");
        let gateway = McpGateway::with_parts(
            daemon.clone(),
            Arc::new(authority),
            Arc::new(pool),
            McpGatewayConfig::new(),
        );
        let socket = dir.path().join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE);
        let listener = bind_mcp_uds(&socket).await.expect("bind mcp uds");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_mcp_uds_with_shutdown(
            listener,
            gateway.clone(),
            async move {
                let _ = stopped.await;
            },
        ));
        Self {
            dir,
            daemon,
            gateway,
            socket,
            stop: Some(stop),
            server: Some(server),
        }
    }

    async fn mint(&self, agent_id: &str, role: &str, mission_id: &str) -> String {
        mint_for(&self.gateway, agent_id, role, mission_id).await
    }

    async fn mint_role(&self, role: CanonicalRole) -> String {
        self.mint(
            &format!("agent-mcp-{}", role.as_str()),
            role.as_str(),
            ids::MISSION_LIVE,
        )
        .await
    }

    async fn post(&self, bearer: Option<&str>, extra: &[(&str, &str)], body: &Value) -> Reply {
        let mut request = http::Request::post("/mcp")
            .header("host", "akortd.local")
            .header("content-type", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        send(
            &self.socket,
            request
                .body(Full::new(Bytes::from(body.to_string())))
                .expect("request"),
        )
        .await
    }

    async fn get(&self, bearer: &str, extra: &[(&str, &str)]) -> Reply {
        let mut request = http::Request::get("/mcp")
            .header("host", "akortd.local")
            .header("accept", "text/event-stream")
            .header("authorization", format!("Bearer {bearer}"));
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        send_headers_only(
            &self.socket,
            request.body(Full::new(Bytes::new())).expect("request"),
        )
        .await
    }

    async fn rpc(&self, bearer: &str, method: &str, params: Value) -> Value {
        let reply = self
            .post(
                Some(bearer),
                &[],
                &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }),
            )
            .await;
        assert_eq!(reply.status, 200, "{method}: {}", reply.text());
        reply.json()
    }

    async fn tool_names(&self, bearer: &str) -> Vec<String> {
        let body = self.rpc(bearer, "tools/list", json!({})).await;
        body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list: {body}"))
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_owned())
            .collect()
    }

    async fn call(&self, bearer: &str, name: &str, arguments: Value) -> Value {
        let body = self
            .rpc(
                bearer,
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert!(body.get("error").is_none(), "{name}: protocol error {body}");
        body["result"].clone()
    }

    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            server.await.expect("join").expect("serve");
        }
        self.daemon.shutdown();
        drop(self.dir);
    }
}

struct Reply {
    status: u16,
    headers: http::HeaderMap,
    body: Bytes,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("json {e}: {}", self.text()))
    }

    fn session_id(&self) -> String {
        self.headers
            .get("mcp-session-id")
            .expect("session id header")
            .to_str()
            .expect("ascii")
            .to_owned()
    }
}

async fn connect(socket: &Path) -> http1::SendRequest<Full<Bytes>> {
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .expect("connect mcp.sock");
    let (sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
}

use hyper::client::conn::http1;

async fn send(socket: &Path, request: http::Request<Full<Bytes>>) -> Reply {
    let mut sender = connect(socket).await;
    let response = sender.send_request(request).await.expect("send");
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: body.collect().await.expect("body").to_bytes(),
    }
}

// SSE responses never end; only the status line and headers are read.
async fn send_headers_only(socket: &Path, request: http::Request<Full<Bytes>>) -> Reply {
    let mut sender = connect(socket).await;
    let response = sender.send_request(request).await.expect("send");
    let (parts, body) = response.into_parts();
    let body = if parts.status.is_success() {
        Bytes::new()
    } else {
        body.collect().await.expect("body").to_bytes()
    };
    Reply {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body,
    }
}

async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str, role: &str, mission_id: &str) {
    let (agent_id, role, mission_id) =
        (agent_id.to_owned(), role.to_owned(), mission_id.to_owned());
    daemon
        .host(move |tx| {
            if tx.get::<v1::Agent>(&agent_id).is_some() {
                return Ok(());
            }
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
                    mission_id,
                    turn_id: format!("turn-{agent_id}"),
                    ..Default::default()
                },
            );
            tx.put(record);
            Ok(())
        })
        .await
        .expect("host")
        .expect("insert agent");
}

async fn ensure_live_pin(daemon: &AkortDaemon, agent_id: &str) -> u64 {
    let agent_id = agent_id.to_owned();
    daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&agent_id) {
                return Ok(pin.generation);
            }
            let generation =
                akort_daemon_authz::agent_tokens::next_pin_generation(tx, &agent_id, 1)?;
            let pin_ref = tx.make_ref("pins", &agent_id, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: agent_id.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut agent) = tx.get::<v1::Agent>(&agent_id).cloned() {
                agent.pin_ref = Some(pin_ref);
                tx.put(agent);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("seed live pin")
}

async fn mint_for(gateway: &McpGateway, agent_id: &str, role: &str, mission_id: &str) -> String {
    let daemon = gateway.daemon();
    ensure_agent(daemon, agent_id, role, mission_id).await;
    let pin_generation = ensure_live_pin(daemon, agent_id).await;
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(mission_id)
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
                mission_id: mission_id.into(),
                owner_epoch,
                pin_generation,
            },
        )
        .await
        .expect("mint token")
        .bearer()
        .to_owned()
}

async fn commit_external_server(daemon: &AkortDaemon, server_key: &str, generation: u64) {
    let server_key = server_key.to_owned();
    daemon
        .host(move |tx| {
            tx.put(v1::McpServer {
                r#ref: Some(tx.make_ref("mcp_servers", &server_key, generation)),
                server_key: server_key.clone(),
                label: server_key.clone(),
                transport_key: "streamable_http".into(),
                state: Some(v1::McpServerState::Enabled as i32),
                ..Default::default()
            });
            let config = json!({
                "transport": {
                    "kind": "streamable_http",
                    "url": format!("http://127.0.0.1:1/{server_key}/ws"),
                },
                "allowed_roles": ["lead"],
            });
            tx.sql
                .execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![
                        format!("{MCP_SERVER_CONFIG_META_PREFIX}{server_key}"),
                        config.to_string()
                    ],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit external server");
}

fn name_set(names: &[String]) -> BTreeSet<&str> {
    names.iter().map(String::as_str).collect()
}

// 1
#[tokio::test]
async fn unauthenticated_grpc_is_rejected_and_actor_authorized_read_and_submit_succeed() {
    use tonic::metadata::MetadataValue;
    let dir = ShortDir::new();
    let daemon = open_in(&dir);

    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = tcp.local_addr().expect("addr");
    let (stop_tcp, stopped_tcp) = tokio::sync::oneshot::channel::<()>();
    let tcp_server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
        tcp,
        daemon.clone(),
        async move {
            let _ = stopped_tcp.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");
    let mut missions =
        akort_rpc::v1::mission_service_client::MissionServiceClient::new(channel.clone());
    let unary = missions
        .list_missions(v1::ListMissionsRequest::default())
        .await
        .expect_err("unauthenticated loopback call");
    assert_eq!(unary.code(), tonic::Code::Unauthenticated);
    let (_tx, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(1);
    let stream = akort_rpc::v1::event_stream_service_client::EventStreamServiceClient::new(channel)
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect_err("unauthenticated loopback stream");
    assert_eq!(stream.code(), tonic::Code::Unauthenticated);
    let _ = stop_tcp.send(());
    tcp_server.await.expect("join").expect("serve");

    let socket = dir.path().join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE);
    let listener = akort_daemon_kernel::ipc::bind_uds(&socket)
        .await
        .expect("uds");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(
        akort_daemon_runtime::server::serve_unix_listener_with_shutdown(
            listener,
            daemon.clone(),
            async move {
                let _ = stopped.await;
            },
        ),
    );
    let path = socket.clone();
    let uds = tonic::transport::Endpoint::try_from("http://[::]:50051")
        .expect("endpoint")
        .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
            let path = path.clone();
            async move {
                Ok::<_, std::io::Error>(TokioIo::new(tokio::net::UnixStream::connect(path).await?))
            }
        }))
        .await
        .expect("connect uds");
    let mut missions = akort_rpc::v1::mission_service_client::MissionServiceClient::new(uds);
    assert_eq!(
        missions
            .list_missions(v1::ListMissionsRequest::default())
            .await
            .expect_err("UDS without token")
            .code(),
        tonic::Code::Unauthenticated
    );
    let mut with_token = tonic::Request::new(v1::ListMissionsRequest::default());
    with_token.metadata_mut().insert(
        akort_daemon_runtime::server::CREDENTIAL_HEADER,
        MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
    );
    assert!(
        !missions
            .list_missions(with_token)
            .await
            .expect("UDS plus session token")
            .into_inner()
            .rows
            .is_empty()
    );
    let _ = stop.send(());
    server.await.expect("join").expect("serve");

    let gateway = McpGateway::new(
        daemon.clone(),
        McpTokenAuthority::new().expect("authority"),
        ExternalMcpPool::new(),
    );
    let bearer = mint_for(
        &gateway,
        "agent-mcp-gw-w1",
        "implementer",
        ids::MISSION_LIVE,
    )
    .await;
    let agent = gateway
        .authority()
        .verify_agent_token(&daemon, &bearer)
        .await
        .expect("verified agent actor");
    let rows = daemon
        .read_authorized(
            &agent,
            ReadScope::Plan {
                mission_id: Some(ids::MISSION_LIVE.into()),
                node_id: None,
            },
            |state| state.rows::<v1::PlanNode>().len(),
        )
        .await
        .expect("actor-authorized read");
    assert!(rows > 0);
    assert_eq!(
        daemon
            .read_authorized(&agent, ReadScope::HostAdmin, |_| ())
            .await
            .expect_err("agent lacks HostAdmin read")
            .code(),
        tonic::Code::PermissionDenied
    );

    let mission_rev = daemon.read(|s| {
        s.get::<v1::Mission>(ids::MISSION_LIVE)
            .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
            .expect("mission revision")
    });
    let pause = |actor: Actor, revision: u64| {
        let daemon = daemon.clone();
        async move {
            daemon
                .submit(
                    &actor,
                    v1::PauseTreeRequest {
                        meta: common::meta(common::mission(ids::MISSION_LIVE), revision),
                    },
                )
                .await
        }
    };
    assert_eq!(
        pause(agent.clone(), mission_rev)
            .await
            .expect_err("agent cannot pause the tree")
            .code(),
        tonic::Code::PermissionDenied
    );
    common::assert_accepted(&pause(owner(), mission_rev).await.expect("owner submit"));
    common::shutdown(daemon);
}

// 2
#[tokio::test]
async fn tools_list_over_the_socket_has_exact_counts_for_all_eleven_roles() {
    let rig = Rig::start("mcp-gw-counts").await;
    let mut counts = Vec::new();
    for role in CanonicalRole::ALL {
        let bearer = rig.mint_role(role).await;
        let names = rig.tool_names(&bearer).await;
        assert!(names.iter().all(|n| n.starts_with("akort.")), "{names:?}");
        assert_eq!(
            names.len(),
            names.iter().collect::<BTreeSet<_>>().len(),
            "{role:?} duplicate tools"
        );
        counts.push(names.len());
    }
    assert_eq!(counts, common::ROLE_TOOL_COUNTS);
    rig.stop().await;
}

// 3
#[tokio::test]
async fn coordinators_never_list_leaf_tools_and_spawn_tools_are_depth_scoped() {
    let rig = Rig::start("mcp-gw-surface").await;
    let listed = |role| {
        let rig = &rig;
        async move {
            let bearer = rig.mint_role(role).await;
            rig.tool_names(&bearer).await
        }
    };
    let root = listed(CanonicalRole::Root).await;
    let sub = listed(CanonicalRole::SubCoordinator).await;
    let lead = listed(CanonicalRole::Lead).await;
    for (label, names) in [("root", &root), ("sub_coordinator", &sub)] {
        let set = name_set(names);
        for tool in [
            "implement",
            "fanout",
            "request_review",
            "run_tests",
            "file_grant",
            "lease_manage",
            "lane_verify",
        ] {
            assert!(
                !set.contains(format!("akort.{tool}").as_str()),
                "{label} has {tool}"
            );
        }
    }
    assert!(name_set(&root).contains("akort.spawn_coordinator"));
    assert!(name_set(&root).contains("akort.spawn_lead"));
    assert!(name_set(&sub).contains("akort.spawn_lead"));
    assert!(!name_set(&sub).contains("akort.spawn_coordinator"));
    assert!(!name_set(&lead).contains("akort.spawn_coordinator"));
    assert!(!name_set(&lead).contains("akort.spawn_lead"));
    for tool in ["implement", "fanout", "request_review", "run_tests"] {
        assert!(
            name_set(&lead).contains(format!("akort.{tool}").as_str()),
            "lead {tool}"
        );
    }
    rig.stop().await;
}

// 4
#[tokio::test]
async fn implement_slice_cap_rejects_five_files_with_next_step_and_passes_one() {
    let rig = Rig::start("mcp-gw-slice").await;
    let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;
    let args = |n: usize| {
        let files: Vec<String> = (0..n).map(|i| format!("src/slice_{i}.rs")).collect();
        json!({ "parent_id": "agent-mcp-lead", "task": "slice cap probe", "owned_files": files })
    };

    let big = rig.call(&lead, "akort.implement", args(5)).await;
    assert_eq!(big["isError"], json!(true), "{big}");
    assert!(big.to_string().contains("SLICE_TOO_LARGE"), "{big}");
    let structured = &big["structuredContent"];
    assert!(structured["next_step"]["hint"].is_string(), "{big}");
    assert_eq!(structured["next_call"], json!("akort.implement"), "{big}");
    assert_eq!(
        structured["args"]["owned_files"]
            .as_array()
            .expect("files")
            .len(),
        4,
        "{big}"
    );

    let one = rig.call(&lead, "akort.implement", args(1)).await;
    assert!(!one.to_string().contains("SLICE_TOO_LARGE"), "{one}");
    assert!(one["structuredContent"]["next_step"].is_object(), "{one}");
    rig.stop().await;
}

// 5
#[tokio::test]
async fn delegate_custom_is_hidden_until_a_custom_role_config_exists() {
    let rig = Rig::start("mcp-gw-custom").await;
    let lead = rig.mint_role(CanonicalRole::Lead).await;
    let before = rig.tool_names(&lead).await;
    assert!(!before.iter().any(|n| n == "akort.delegate_custom"));
    assert_eq!(before.len(), 27);

    rig.daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "INSERT INTO meta (key, value) VALUES (?1, '{}')",
                    [format!(
                        "{}auditor",
                        akort_daemon_authz::role_config::ROLE_CONFIG_META_PREFIX
                    )],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("write custom role");

    let after = rig.tool_names(&lead).await;
    assert!(
        after.iter().any(|n| n == "akort.delegate_custom"),
        "{after:?}"
    );
    assert_eq!(after.len(), 28);
    let direct = list_configured_tools_for_actor(
        &rig.daemon,
        &rig.gateway
            .authority()
            .verify_agent_token(&rig.daemon, &lead)
            .await
            .expect("lead actor"),
    )
    .await
    .expect("configured list");
    assert_eq!(direct.len(), 28);
    rig.stop().await;
}

// 6
#[test]
fn turn_one_header_has_no_doc_bodies_and_every_section_is_under_the_limit() {
    const BODY: &str = "ARCHITECTURE-DOC-BODY-SENTINEL-";
    let hints = [
        DocHint {
            id: "doc-invariants".into(),
            summary: "no shared mutable state".into(),
            kind: DocKind::Invariant,
        },
        DocHint {
            id: "doc-background".into(),
            summary: "history".into(),
            kind: DocKind::Background,
        },
    ];
    let ctx = RoleInstructionContext {
        mission_id: ids::MISSION_LIVE.into(),
        agent_id: ids::AGENT_COORDINATOR.into(),
        thread_id: "thread-1".into(),
        depth: 1,
        worktree_path: Some("/work/lane".into()),
        owned_files: (0..400)
            .map(|i| format!("crates/x/src/file_{i:03}.rs"))
            .collect(),
        interaction_mode: None,
        stages: vec![],
    };
    const { assert!(MAX_SECTION_BYTES < HARD_SECTION_LIMIT_BYTES && HARD_SECTION_LIMIT_BYTES == 4_000) };
    for role in CanonicalRole::ALL {
        let instructions = build_role_instructions(role)
            .with_session_context(&ctx)
            .with_doc_hints(&hints);
        instructions.verify_bounds().expect("bounds");
        for section in &instructions.sections {
            assert!(
                section.byte_len() < 4_000 && section.byte_len() <= MAX_SECTION_BYTES,
                "{role:?}/{} is {} bytes",
                section.id,
                section.byte_len()
            );
        }
        let rendered = instructions.render();
        assert!(!rendered.contains(BODY));
        assert!(
            !rendered.contains("<roles>"),
            "{role:?} dumps a role catalog"
        );
        let docs = instructions
            .sections
            .iter()
            .find(|s| s.id == "matching_doc_ids")
            .expect("doc pointer section");
        assert!(docs.body.len() <= 60 * 4, "{}", docs.body.len());
        assert!(docs.body.contains("[kind=invariant] doc-invariants"));
        assert!(!instructions.static_prefix().contains("doc-invariants"));
    }
}

// 7
#[tokio::test]
async fn bad_origin_gets_403_and_session_ids_are_bound_to_their_creator() {
    let rig = Rig::start("mcp-gw-origin").await;
    let alice = rig
        .mint("agent-mcp-alice", "implementer", ids::MISSION_LIVE)
        .await;
    let bob = rig
        .mint("agent-mcp-bob", "implementer", ids::MISSION_LIVE)
        .await;
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });

    for origin in [
        "https://evil.example",
        "http://evil.example",
        "http://localhost.evil.example",
        "null",
    ] {
        let reply = rig.post(Some(&alice), &[("origin", origin)], &list).await;
        assert_eq!(reply.status, 403, "{origin}: {}", reply.text());
        let anon = rig.post(None, &[("origin", origin)], &list).await;
        assert_eq!(anon.status, 403, "origin is checked before auth: {origin}");
    }
    assert_eq!(
        rig.get(&alice, &[("origin", "https://evil.example")])
            .await
            .status,
        403
    );
    assert_eq!(
        rig.post(Some(&alice), &[("origin", "http://127.0.0.1:4321")], &list)
            .await
            .status,
        200
    );
    assert_eq!(rig.post(None, &[], &list).await.status, 401);

    let init = rig
        .post(
            Some(&alice),
            &[],
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await;
    assert_eq!(init.status, 200);
    let sid = init.session_id();
    assert_eq!(rig.gateway.session_count(), 1);

    let own = rig
        .post(Some(&alice), &[("mcp-session-id", &sid)], &list)
        .await;
    assert_eq!(own.status, 200, "{}", own.text());
    let stolen = rig
        .post(Some(&bob), &[("mcp-session-id", &sid)], &list)
        .await;
    assert_eq!(stolen.status, 403, "{}", stolen.text());
    assert_eq!(rig.get(&bob, &[("mcp-session-id", &sid)]).await.status, 403);
    let delete = http::Request::delete("/mcp")
        .header("host", "akortd.local")
        .header("authorization", format!("Bearer {bob}"))
        .header("mcp-session-id", &sid)
        .body(Full::new(Bytes::new()))
        .expect("request");
    assert_eq!(send(&rig.socket, delete).await.status, 403);
    assert_eq!(
        rig.gateway.session_count(),
        1,
        "bob could not close alice's session"
    );
    assert_eq!(
        rig.get(&alice, &[("mcp-session-id", &sid)]).await.status,
        200
    );
    rig.stop().await;
}

// 8
#[derive(Default)]
struct FakeExternal {
    initializes: parking_lot::Mutex<BTreeMap<String, usize>>,
    calls: AtomicUsize,
    fail_calls: std::sync::atomic::AtomicBool,
}

impl ExternalHttpClient for FakeExternal {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        Box::pin(async move {
            let mut headers = BTreeMap::new();
            let mut body = Bytes::new();
            if let Some(sent) = request.body.as_deref() {
                let sent: Value = serde_json::from_slice(sent)?;
                let result = match sent["method"].as_str() {
                    Some("initialize") => {
                        *self
                            .initializes
                            .lock()
                            .entry(request.url.clone())
                            .or_default() += 1;
                        headers.insert("mcp-session-id".to_owned(), "ext-session".to_owned());
                        Some(json!({}))
                    }
                    Some("tools/list") if request.url.contains("/broken/") => Some(json!({})),
                    Some("tools/list") => Some(json!({ "tools": [
                        { "name": "lookup", "description": "d", "inputSchema": { "type": "object" } }
                    ] })),
                    Some("tools/call") if self.fail_calls.load(Ordering::Acquire) => {
                        self.calls.fetch_add(1, Ordering::AcqRel);
                        return Err(McpError::Internal("transport down".into()));
                    }
                    Some("tools/call") => {
                        self.calls.fetch_add(1, Ordering::AcqRel);
                        Some(
                            json!({ "content": [{ "type": "text", "text": request.url }], "isError": false }),
                        )
                    }
                    _ => None,
                };
                if let Some(result) = result {
                    body = Bytes::from(serde_json::to_vec(
                        &json!({ "jsonrpc": "2.0", "id": sent["id"], "result": result }),
                    )?);
                }
            }
            Ok(ExternalHttpResponse {
                status: http::StatusCode::OK,
                headers,
                body,
            })
        })
    }
}

#[tokio::test]
async fn external_pool_keys_workers_by_server_credential_and_workspace() {
    let fake = Arc::new(FakeExternal::default());
    let pool =
        ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
    let spec = |cred: &str, ws: &str| {
        ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::StreamableHttp {
                url: format!("http://127.0.0.1:1/{cred}/{ws}"),
                headers: BTreeMap::new(),
            },
            cred,
            ws,
        )
        .with_allowed_roles(["lead"])
    };
    let key = |cred: &str, ws: &str| PoolKey {
        server_key: "docs".into(),
        credential_scope_digest: cred.into(),
        workspace_scope: ws.into(),
    };
    for (cred, ws) in [("cred-a", "ws-1"), ("cred-a", "ws-2"), ("cred-b", "ws-1")] {
        assert_eq!(
            pool.register_server(spec(cred, ws)).expect("register"),
            key(cred, ws)
        );
    }
    for (agent, cred, ws) in [
        ("agent-a1", "cred-a", "ws-1"),
        ("agent-a2", "cred-a", "ws-1"),
        ("agent-a3", "cred-a", "ws-2"),
        ("agent-b1", "cred-b", "ws-1"),
    ] {
        pool.bind_agent_scope(agent, cred, ws).expect("bind");
    }
    let actor = |agent: &str| {
        Actor::agent(
            format!("tok-{agent}"),
            agent,
            "lead",
            ids::MISSION_LIVE,
            1,
            1,
        )
    };

    let daemon_dir = ShortDir::new();
    let daemon = open_in(&daemon_dir);
    // Agent discovery is fenced by committed state, so scope keying is listed per scope.
    for (cred, ws) in [
        ("cred-a", "ws-1"),
        ("cred-a", "ws-1"),
        ("cred-a", "ws-2"),
        ("cred-b", "ws-1"),
    ] {
        let tools = pool
            .list_tools_for_scope(&owner(), cred, ws)
            .await
            .expect("list scope");
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["ext__docs__lookup"],
            "{cred}/{ws}"
        );
    }
    for agent in ["agent-a1", "agent-unbound"] {
        assert!(
            pool.list_tools_for_actor(&daemon, &actor(agent))
                .await
                .is_empty(),
            "{agent} holds no committed server grant"
        );
    }
    assert_eq!(
        pool.active_pool_keys(),
        [
            key("cred-a", "ws-1"),
            key("cred-a", "ws-2"),
            key("cred-b", "ws-1")
        ]
    );
    let initializes = fake.initializes.lock().clone();
    assert_eq!(initializes.len(), 3, "{initializes:?}");
    assert!(
        initializes.values().all(|n| *n == 1),
        "same scope shares one worker: {initializes:?}"
    );

    pool.bind_agent_scope("owner", "cred-b", "ws-1")
        .expect("bind owner");
    let result = pool
        .call_tool(&daemon, &owner(), "ext__docs__lookup", json!({}))
        .await
        .expect("owner call");
    assert!(
        result.payload.to_string().contains("/cred-b/ws-1"),
        "{}",
        result.payload
    );

    pool.bind_agent_scope("agent-c1", "cred-c", "ws-1")
        .expect("bind");
    let denied = pool
        .call_tool(&daemon, &actor("agent-c1"), "ext__docs__lookup", json!({}))
        .await
        .expect_err("a foreign credential cannot reach another scope's worker");
    assert_eq!(denied.code(), "NOT_FOUND");
    assert_eq!(fake.calls.load(Ordering::Acquire), 1);
    assert_eq!(pool.active_pool_keys().len(), 3);
    daemon.shutdown();
}

// 9
async fn put_normal(daemon: &AkortDaemon, i: u64) {
    daemon
        .host(move |tx| {
            let mut node = tx
                .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                .cloned()
                .expect("node");
            node.revision += 1;
            node.title = Some(format!(
                "Map view update iteration {i:02} with extra detail"
            ));
            tx.put(node);
            Ok(())
        })
        .await
        .expect("host")
        .expect("normal event");
}

async fn emit_critical(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            let mut mission = tx
                .get::<v1::Mission>(ids::MISSION_LIVE)
                .cloned()
                .expect("mission");
            mission.pause_phase = Some(v1::PausePhase::Paused as i32);
            tx.put(mission);
            Ok(())
        })
        .await
        .expect("host")
        .expect("critical event");
}

#[tokio::test]
async fn dual_cursor_preamble_never_skips_normal_events_and_replays_after_a_crash() {
    const AGENT: &str = "agent-w001";
    let dir = ShortDir::new();
    let daemon = open_in(&dir);
    let builder = DeltaPreambleBuilder::new();

    initialize_cursors_at_head(&daemon, AGENT)
        .await
        .expect("init");
    let clean = builder
        .build(&daemon, AGENT, Some(daemon.stream_epoch()))
        .await
        .expect("clean build");
    assert!(clean.is_clean());
    assert_eq!(
        clean.as_str().len(),
        0,
        "empty state is a zero-byte preamble"
    );
    assert_eq!(clean.estimated_tokens(), 0);

    for i in 0..45 {
        put_normal(&daemon, i).await;
    }
    let normal_tail = daemon.head();
    emit_critical(&daemon).await;
    let head = daemon.head();
    assert!(head > normal_tail);

    let first = builder
        .build(&daemon, AGENT, Some(daemon.stream_epoch()))
        .await
        .expect("first delta");
    let PreambleResult::Delta {
        ref text,
        critical_count,
        normal_count,
        deferred_normal_count,
        pending_cursors,
        ..
    } = first
    else {
        panic!("expected delta, got {first:?}");
    };
    assert!(text.len() <= MAX_DELTA_PREAMBLE_BYTES);
    assert!(critical_count >= 1 && text.contains("[Pause]"), "{text}");
    assert!(deferred_normal_count > 0 && normal_count > 0);
    assert_eq!(pending_cursors.critical_cursor_seq, head);
    assert!(
        pending_cursors.normal_cursor_seq < normal_tail,
        "a later critical event must not advance the normal cursor past unrendered normal events"
    );
    assert!(text.find("[DELTA CRITICAL]") < text.find("[DELTA NORMAL]"));
    let before = read_cursors(&daemon, AGENT).await.expect("cursors");
    assert!(
        before.critical_cursor_seq < head,
        "nothing committed before acceptance"
    );

    // Crash before commit: reopen the same ledger and rebuild.
    let epoch = daemon.stream_epoch().to_owned();
    common::shutdown(daemon);
    let daemon = open_in(&dir);
    assert_eq!(
        daemon.stream_epoch(),
        epoch,
        "the stream epoch survives a restart"
    );
    let replay = builder
        .build(&daemon, AGENT, Some(&epoch))
        .await
        .expect("replay after crash");
    assert_eq!(
        replay, first,
        "an undelivered preamble replays byte-identically"
    );

    commit_delivered_cursors(&daemon, AGENT, pending_cursors)
        .await
        .expect("commit");
    let mut delivered_normal = normal_count;
    for turn in 0..20 {
        match builder
            .build(&daemon, AGENT, Some(&epoch))
            .await
            .expect("next delta")
        {
            PreambleResult::Clean { .. } => {
                assert_eq!(
                    delivered_normal, 45,
                    "every normal event delivered exactly once"
                );
                let done = read_cursors(&daemon, AGENT).await.expect("cursors");
                assert_eq!(done.critical_cursor_seq, head);
                assert_eq!(done.normal_cursor_seq, head);
                common::shutdown(daemon);
                return;
            }
            PreambleResult::Delta {
                critical_count,
                normal_count,
                pending_cursors,
                ..
            } => {
                assert_eq!(
                    critical_count, 0,
                    "turn {turn}: committed critical events never replay"
                );
                delivered_normal += normal_count;
                commit_delivered_cursors(&daemon, AGENT, pending_cursors)
                    .await
                    .expect("commit");
            }
            PreambleResult::SnapshotExpired { .. } => panic!("unexpected snapshot expiry"),
        }
    }
    panic!("preamble drain did not converge");
}

// 10
#[tokio::test]
async fn every_tools_call_result_carries_next_step() {
    let rig = Rig::start("mcp-gw-next-step").await;
    let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;
    let worker = rig
        .mint("agent-mcp-worker", "implementer", ids::MISSION_LIVE)
        .await;
    let files = |n: usize| (0..n).map(|i| format!("src/n_{i}.rs")).collect::<Vec<_>>();
    let cases = [
        (
            &lead,
            "akort.plan_manage",
            json!({ "action": "list_nodes" }),
            false,
        ),
        (
            &lead,
            "akort.implement",
            json!({ "parent_id": "agent-mcp-lead", "task": "t", "owned_files": files(5) }),
            true,
        ),
        (
            &lead,
            "akort.implement",
            json!({ "parent_id": "agent-mcp-lead", "task": "t", "owned_files": files(1) }),
            false,
        ),
        (&worker, "akort.spawn_lead", json!({ "task": "x" }), true),
        (&lead, "akort.stage_update", json!({}), true),
    ];
    let mut successes = 0;
    for (bearer, tool, args, expect_error) in cases {
        let result = rig.call(bearer, tool, args.clone()).await;
        let step = &result["structuredContent"]["next_step"];
        assert!(step.is_object(), "{tool} {args}: {result}");
        assert!(
            step["hint"].as_str().is_some_and(|h| !h.is_empty()),
            "{tool}: {result}"
        );
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().expect("text"))
                .expect("text is json");
        assert_eq!(
            &text["next_step"], step,
            "{tool}: content mirrors structuredContent"
        );
        if expect_error {
            assert_eq!(result["isError"], json!(true), "{tool}: {result}");
        } else if result["isError"] == json!(false) {
            successes += 1;
        }
    }
    assert!(
        successes >= 1,
        "at least one successful call carried next_step"
    );
    rig.stop().await;
}

// 11
#[tokio::test]
async fn malformed_tools_call_envelopes_and_unknown_builtin_names_are_jsonrpc_errors() {
    let rig = Rig::start("mcp-gw-envelope").await;
    let worker = rig
        .mint("agent-mcp-worker", "implementer", ids::MISSION_LIVE)
        .await;
    for params in [
        json!([]),
        json!({}),
        json!({ "name": 3 }),
        json!({ "name": "akort.stage_update", "arguments": [] }),
        json!({ "name": "akort.stage_update", "arguments": "x" }),
        json!({ "name": "akort.stage_update", "arguments": null }),
        json!({ "name": "akort.no_such_tool" }),
        json!({ "name": "bogus", "arguments": {} }),
    ] {
        let body = rig.rpc(&worker, "tools/call", params.clone()).await;
        assert_eq!(body["error"]["code"], json!(-32602), "{params}: {body}");
        assert_eq!(
            body["error"]["data"]["akort_code"],
            json!("INVALID_ARGUMENT"),
            "{params}: {body}"
        );
        assert!(body.get("result").is_none(), "{params}: {body}");
    }
    rig.stop().await;
}

// 12
#[tokio::test]
async fn unknown_external_tool_names_are_jsonrpc_errors_and_advertised_ones_dispatch() {
    let fake = Arc::new(FakeExternal::default());
    let pool =
        ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
    pool.register_server(
        ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/cred/ws".into(),
                headers: BTreeMap::new(),
            },
            "cred",
            "ws",
        )
        .with_allowed_roles(["lead"])
        .with_generation(1),
    )
    .expect("register");
    pool.bind_agent_scope("agent-mcp-lead", "cred", "ws")
        .expect("bind");
    let dir = ShortDir::new();
    let daemon = open_in(&dir);
    commit_external_server(&daemon, "docs", 1).await;
    let rig = Rig::serve(dir, daemon, pool).await;
    let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;

    for name in ["ext__docs__missing", "ext__nosuch__lookup", "ext__"] {
        let body = rig
            .rpc(
                &lead,
                "tools/call",
                json!({ "name": name, "arguments": {} }),
            )
            .await;
        assert_eq!(body["error"]["code"], json!(-32602), "{name}: {body}");
        assert!(body.get("result").is_none(), "{name}: {body}");
    }
    assert_eq!(fake.calls.load(Ordering::Acquire), 0);

    let ok = rig.call(&lead, "ext__docs__lookup", json!({})).await;
    assert_eq!(ok["isError"], json!(false), "{ok}");
    assert!(ok["structuredContent"]["next_step"].is_object(), "{ok}");
    assert_eq!(fake.calls.load(Ordering::Acquire), 1);
    rig.stop().await;
}

// 12b
#[tokio::test]
async fn external_transport_failure_reports_the_minted_client_request_id() {
    let fake = Arc::new(FakeExternal::default());
    fake.fail_calls.store(true, Ordering::Release);
    let pool =
        ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
    pool.register_server(
        ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/cred/ws".into(),
                headers: BTreeMap::new(),
            },
            "cred",
            "ws",
        )
        .with_allowed_roles(["lead"])
        .with_generation(1),
    )
    .expect("register");
    pool.bind_agent_scope("agent-mcp-lead", "cred", "ws")
        .expect("bind");
    let dir = ShortDir::new();
    let daemon = open_in(&dir);
    commit_external_server(&daemon, "docs", 1).await;
    let rig = Rig::serve(dir, daemon, pool).await;
    let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;

    let result = rig.call(&lead, "ext__docs__lookup", json!({})).await;
    assert_eq!(result["isError"], json!(true), "{result}");
    assert_eq!(fake.calls.load(Ordering::Acquire), 1, "{result}");
    let id = result["structuredContent"]["error"]["client_request_id"]
        .as_str()
        .unwrap_or_else(|| panic!("error carries the call's request id: {result}"));
    akort_proto::parse_request_id("client_request_id", id).expect("a minted UUIDv7");
    assert_eq!(result["_meta"]["client_request_id"], json!(id), "{result}");
    rig.stop().await;
}

// 12c
async fn put_custom_role(daemon: &AkortDaemon, role_key: &str, base: Option<&str>) {
    let (role_key, base) = (role_key.to_owned(), base.map(str::to_owned));
    daemon
        .host(move |tx| {
            let issue = |_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported);
            tx.sql
                .execute(
                    "INSERT INTO meta (key, value) VALUES (?1, '{}')",
                    [format!(
                        "{}{role_key}",
                        akort_daemon_authz::role_config::ROLE_CONFIG_META_PREFIX
                    )],
                )
                .map_err(issue)?;
            if let Some(base) = base {
                tx.sql
                    .execute(
                        "INSERT INTO custom_role_bases (role_key, base_role, updated_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                        [&role_key, &base],
                    )
                    .map_err(issue)?;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("write custom role");
}

#[tokio::test]
async fn custom_roles_reach_external_servers_through_their_base_class() {
    let fake = Arc::new(FakeExternal::default());
    let pool =
        ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
    pool.register_server(
        ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/cred/ws".into(),
                headers: BTreeMap::new(),
            },
            "cred",
            "ws",
        )
        .with_allowed_roles(["lead"])
        .with_generation(1),
    )
    .expect("register");
    for agent in ["agent-lead-bot", "agent-plain-bot"] {
        pool.bind_agent_scope(agent, "cred", "ws").expect("bind");
    }
    let dir = ShortDir::new();
    let daemon = open_in(&dir);
    commit_external_server(&daemon, "docs", 1).await;
    put_custom_role(&daemon, "lead-bot", Some("lead")).await;
    put_custom_role(&daemon, "plain-bot", None).await;
    let rig = Rig::serve(dir, daemon, pool).await;

    let based = rig
        .mint("agent-lead-bot", "lead-bot", ids::MISSION_LIVE)
        .await;
    let ok = rig.call(&based, "ext__docs__lookup", json!({})).await;
    assert_eq!(ok["isError"], json!(false), "{ok}");
    assert_eq!(fake.calls.load(Ordering::Acquire), 1);

    let plain = rig
        .mint("agent-plain-bot", "plain-bot", ids::MISSION_LIVE)
        .await;
    let denied = rig
        .rpc(
            &plain,
            "tools/call",
            json!({ "name": "ext__docs__lookup", "arguments": {} }),
        )
        .await;
    assert!(denied.get("error").is_some(), "{denied}");
    assert_eq!(
        fake.calls.load(Ordering::Acquire),
        1,
        "default Researcher stays denied"
    );
    rig.stop().await;
}

// 13
#[tokio::test]
async fn genuine_tool_failures_stay_is_error_results_with_next_step() {
    let rig = Rig::start("mcp-gw-tool-failure").await;
    let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;
    let worker = rig
        .mint("agent-mcp-worker", "implementer", ids::MISSION_LIVE)
        .await;
    for (bearer, tool, args) in [
        (&lead, "akort.stage_update", json!({})),
        (&worker, "akort.spawn_lead", json!({ "task": "x" })),
    ] {
        let result = rig.call(bearer, tool, args).await;
        assert_eq!(result["isError"], json!(true), "{tool}: {result}");
        let hint = &result["structuredContent"]["next_step"]["hint"];
        assert!(
            hint.as_str().is_some_and(|h| !h.is_empty()),
            "{tool}: {result}"
        );
    }
    rig.stop().await;
}

// 14
#[tokio::test]
async fn an_unrelated_servers_listing_failure_does_not_change_unknown_tool_resolution() {
    let fake = Arc::new(FakeExternal::default());
    let pool =
        ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
    for server in ["docs", "broken"] {
        pool.register_server(
            ExternalMcpServerSpec::new(
                server,
                ExternalMcpTransport::StreamableHttp {
                    url: format!("http://127.0.0.1:1/{server}/ws"),
                    headers: BTreeMap::new(),
                },
                "cred",
                "ws",
            )
            .with_allowed_roles(["lead"])
            .with_generation(1),
        )
        .expect("register");
    }
    pool.bind_agent_scope("agent-mcp-lead", "cred", "ws")
        .expect("bind");
    let dir = ShortDir::new();
    let daemon = open_in(&dir);
    for server in ["docs", "broken"] {
        commit_external_server(&daemon, server, 1).await;
    }
    let rig = Rig::serve(dir, daemon, pool).await;
    let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;

    for name in ["ext__docs__missing", "ext__nosuch__lookup"] {
        let body = rig
            .rpc(
                &lead,
                "tools/call",
                json!({ "name": name, "arguments": {} }),
            )
            .await;
        assert_eq!(body["error"]["code"], json!(-32602), "{name}: {body}");
        assert!(body.get("result").is_none(), "{name}: {body}");
    }

    let broken = rig.call(&lead, "ext__broken__lookup", json!({})).await;
    assert_eq!(broken["isError"], json!(true), "{broken}");
    assert!(
        broken["structuredContent"]["next_step"]["hint"]
            .as_str()
            .is_some_and(|h| !h.is_empty()),
        "{broken}"
    );

    let ok = rig.call(&lead, "ext__docs__lookup", json!({})).await;
    assert_eq!(ok["isError"], json!(false), "{ok}");
    assert!(ok["structuredContent"]["next_step"].is_object(), "{ok}");
    assert_eq!(fake.calls.load(Ordering::Acquire), 1);

    let listed = rig.tool_names(&lead).await;
    assert!(
        listed.iter().any(|n| n == "ext__docs__lookup"),
        "{listed:?}"
    );
    assert!(
        listed.iter().all(|n| !n.starts_with("ext__broken__")),
        "{listed:?}"
    );
    assert!(
        listed.iter().any(|n| n.starts_with("akort.")),
        "built-ins stay listed: {listed:?}"
    );
    rig.stop().await;
}

async fn mint_launch_bearer(
    gateway: &McpGateway,
    agent_id: &str,
    mission_id: &str,
    pin_generation: u64,
) -> akort_daemon_mcp::mcp::MintedAgentToken {
    let (authority, spec) = (
        gateway.authority().clone(),
        MintTokenSpec {
            agent_id: agent_id.into(),
            role_key: "implementer".into(),
            mission_id: mission_id.into(),
            owner_epoch: 1,
            pin_generation,
        },
    );
    gateway
        .daemon()
        .host(move |tx| Ok(authority.mint_superseding_in_tx(tx, &spec)))
        .await
        .expect("host")
        .expect("tx")
        .expect("mint launch bearer")
}

#[tokio::test]
async fn respawn_revokes_superseded_bearer() {
    let rig = Rig::start("mcp-gw-respawn").await;
    let agent = "agent-mcp-respawn";
    ensure_agent(&rig.daemon, agent, "implementer", ids::MISSION_LIVE).await;
    let pin = ensure_live_pin(&rig.daemon, agent).await;
    let tools = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });

    let first = mint_launch_bearer(&rig.gateway, agent, ids::MISSION_LIVE, pin).await;
    assert_eq!(
        rig.post(Some(first.bearer()), &[], &tools).await.status,
        200
    );

    let second = mint_launch_bearer(&rig.gateway, agent, ids::MISSION_LIVE, pin).await;
    let old = rig.post(Some(first.bearer()), &[], &tools).await;
    assert_eq!(old.status, 403, "{}", old.text());
    assert_eq!(
        old.json()["error"]["data"]["akort_code"],
        json!("PERMISSION_DENIED")
    );
    assert_eq!(
        rig.post(Some(second.bearer()), &[], &tools).await.status,
        200
    );

    let other = "agent-mcp-respawn-bystander";
    ensure_agent(&rig.daemon, other, "implementer", ids::MISSION_LIVE).await;
    let other_pin = ensure_live_pin(&rig.daemon, other).await;
    let bystander = mint_launch_bearer(&rig.gateway, other, ids::MISSION_LIVE, other_pin).await;
    mint_launch_bearer(&rig.gateway, agent, ids::MISSION_LIVE, pin).await;
    assert_eq!(
        rig.post(Some(bystander.bearer()), &[], &tools).await.status,
        200,
        "another agent's bearer survives this agent's respawn"
    );
    rig.stop().await;
}

mod pin_bearer {
    use akort_daemon_containment::process::ProcfsHost;
    use akort_daemon_harness::hibernation::{Hibernator, WakeOutcome};
    use akort_daemon_harness::memory::FakeSampler;
    use akort_daemon_harness::runner::PoolRunner;
    use akort_daemon_harness::settle::TurnLedger;
    use akort_daemon_kernel::Io;
    use akort_daemon_kernel::outbox::OUTBOX_KIND_RESTART_AGENT;
    use akort_daemon_kernel::session::{
        PoolError, Prepared, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    };
    use akort_daemon_kernel::state::DaemonState;
    use akort_daemon_mission::handoff::Route;
    use akort_daemon_mission::harness::session_store as store;
    use akort_daemon_runtime::bound;
    use akort_daemon_runtime::daemon::AkortDaemon;
    use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
    use akort_providers::pool::{
        CancelOutcome, FakeAdapter, LaunchSpec, ReattachRefused, Reattached, RuntimeAdapter,
        TerminateOutcome, TurnAccepted, TurnAttempt, TurnReconcile, TurnRequest,
    };
    use akort_providers::registry::RuntimeTable;

    use super::*;

    const AGENT: &str = "agent-mcp-pinned";

    struct EnvRecorder {
        fake: Arc<FakeAdapter>,
        envs: parking_lot::Mutex<Vec<BTreeMap<String, String>>>,
    }

    impl EnvRecorder {
        fn bearer(&self, launch: usize) -> String {
            self.envs.lock()[launch]
                .get("AKORT_AGENT_TOKEN")
                .cloned()
                .expect("the launch carried a bearer")
        }
    }

    impl RuntimeAdapter for EnvRecorder {
        fn adapter_key(&self) -> &'static str {
            self.fake.adapter_key()
        }
        fn runtime_class(&self) -> RuntimeClass {
            self.fake.runtime_class()
        }
        fn prepare<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
        ) -> Io<'a, Result<Prepared, PoolError>> {
            self.fake.prepare(key, spec)
        }
        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.envs.lock().push(spec.env.clone());
            self.fake.spawn(key, spec, binding)
        }
        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.envs.lock().push(spec.env.clone());
            self.fake.resume(key, spec, external_session_id, binding)
        }
        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<Reattached, ReattachRefused>> {
            self.fake.reattach(key, binding)
        }
        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
            self.fake.terminate(launch)
        }
        fn deliver_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            turn: &'a TurnRequest,
        ) -> Io<'a, Result<TurnAccepted, PoolError>> {
            self.fake.deliver_turn(launch, turn)
        }
        fn reconcile_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            intent_key: &'a str,
        ) -> Io<'a, TurnReconcile> {
            self.fake.reconcile_turn(launch, intent_key)
        }
        fn turn_identity<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
        ) -> Io<'a, Option<String>> {
            self.fake.turn_identity(launch, attempt)
        }
        fn cancel_provider_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
            provider_turn_id: &'a str,
        ) -> Io<'a, CancelOutcome> {
            self.fake
                .cancel_provider_turn(launch, attempt, provider_turn_id)
        }
    }

    struct Specs;

    impl LaunchSpecSource for Specs {
        fn launch_spec(
            &self,
            _state: &DaemonState,
            _key: &SessionKey,
        ) -> Result<LaunchSpec, WorkspaceError> {
            Ok(LaunchSpec {
                cwd: std::env::temp_dir(),
                ..LaunchSpec::default()
            })
        }
    }

    fn claude_route() -> v1::RouteTarget {
        v1::RouteTarget {
            environment_id: ids::ENV_LOCAL.into(),
            harness_key: ids::HARNESS_CLAUDE.into(),
            model_key: ids::MODEL_CLAUDE_OPUS.into(),
            pool_key: ids::POOL_CLAUDE.into(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        }
    }

    fn pin_of(daemon: &AkortDaemon) -> v1::Pin {
        daemon
            .read(|s| s.get::<v1::Pin>(AGENT).cloned())
            .expect("pin")
    }

    async fn route_to(daemon: &AkortDaemon, account: &str) -> v1::Pin {
        let receipt = daemon
            .submit(
                &common::owner(),
                v1::SetAgentRouteRequest {
                    meta: common::meta(common::entity(AGENT), 0),
                    agent_id: AGENT.into(),
                    target_route: Some(claude_route()),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                    apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                    expected_generation: pin_of(daemon).generation,
                    target_account_key: Some(account.into()),
                },
            )
            .await
            .expect("set route");
        common::assert_accepted(&receipt);
        pin_of(daemon)
    }

    async fn restart_rows(daemon: &AkortDaemon) -> i64 {
        daemon
            .query_ledger(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = ?1",
                    [OUTBOX_KIND_RESTART_AGENT],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("count restarts")
    }

    async fn status(rig: &Rig, bearer: &str) -> u16 {
        rig.post(
            Some(bearer),
            &[],
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        )
        .await
        .status
    }

    #[tokio::test]
    async fn warm_claude_session_gets_a_credentialed_relaunch_when_the_pin_generation_moves() {
        let rig = Rig::start("mcp-gw-pinned").await;
        let daemon = rig.daemon.clone();
        ensure_agent(&daemon, AGENT, "implementer", ids::MISSION_LIVE).await;
        ensure_live_pin(&daemon, AGENT).await;
        daemon
            .host(|tx| {
                let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
                agent.state = Some(v1::AgentState::Waiting as i32);
                tx.put(agent);
                tx.internal()
                    .agents
                    .get_mut(AGENT)
                    .expect("meta")
                    .turn_settled = true;
                Ok(())
            })
            .await
            .expect("host")
            .expect("settle agent");

        let recorder = Arc::new(EnvRecorder {
            fake: Arc::new(FakeAdapter::new(
                "claude",
                RuntimeClass::PerSessionSubprocess,
            )),
            envs: parking_lot::Mutex::new(Vec::new()),
        });
        let registry = RuntimeTable::empty().with(recorder.clone());
        let hibernator = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                common::clock(),
                Arc::new(ProcfsHost),
            )
            .with_registry(&registry)
            .with_launch_specs(Arc::new(Specs))
            .with_token_authority(rig.gateway.authority().clone()),
        );
        let runner = PoolRunner::new(
            daemon.clone(),
            &registry,
            hibernator.clone(),
            Arc::new(TurnLedger::new(daemon.clone())),
        );

        let team = route_to(&daemon, ids::ACCOUNT_CLAUDE_TEAM).await;
        let team_key = Route::new(&claude_route(), ids::ACCOUNT_CLAUDE_TEAM).session_key(AGENT);
        let turn = bound::harness::write(&daemon, |tx| Ok(store::turn_fence(tx, AGENT)))
            .await
            .expect("fence");
        assert!(matches!(
            hibernator
                .launch_fresh(&team_key, turn)
                .await
                .expect("launch"),
            WakeOutcome::Resumed { .. }
        ));
        let first = recorder.bearer(0);
        assert_eq!(status(&rig, &first).await, 200);

        let same = route_to(&daemon, ids::ACCOUNT_CLAUDE_TEAM).await;
        assert_eq!(same.generation, team.generation, "a no-op keeps the pin");
        assert_eq!(restart_rows(&daemon).await, 0);
        assert_eq!(status(&rig, &first).await, 200, "no-op keeps MCP access");

        let max = route_to(&daemon, ids::ACCOUNT_CLAUDE_MAX).await;
        assert!(max.generation > team.generation);
        assert_eq!(status(&rig, &first).await, 403);
        assert_eq!(restart_rows(&daemon).await, 0, "the target was never warm");

        let back = route_to(&daemon, ids::ACCOUNT_CLAUDE_TEAM).await;
        assert!(
            back.generation > max.generation,
            "never a released generation"
        );
        assert_eq!(
            restart_rows(&daemon).await,
            1,
            "the warm session must relaunch"
        );
        let drained = daemon.drain_agent_outbox(&runner).await.expect("drain");
        assert_eq!(drained.settled, 1, "{drained:?}");

        let relaunched = recorder.envs.lock().len() - 1;
        let fresh = recorder.bearer(relaunched);
        assert_ne!(fresh, first);
        assert_eq!(
            status(&rig, &fresh).await,
            200,
            "the relaunch is credentialed"
        );
        assert_eq!(status(&rig, &first).await, 403);
        rig.stop().await;
    }
}

mod wave3c_e {
    use super::*;
    use akort_daemon_authz::authz::effective_role_class;
    use akort_daemon_authz::role_config::ROLE_CONFIG_META_PREFIX;

    async fn sql(daemon: &AkortDaemon, statement: &'static str, args: Vec<String>) {
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(statement, rusqlite::params_from_iter(args))
                    .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("sql");
    }

    async fn configure_role(daemon: &AkortDaemon, role: &str) {
        sql(
            daemon,
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, '{}')",
            vec![format!("{ROLE_CONFIG_META_PREFIX}{role}")],
        )
        .await;
    }

    async fn set_base(daemon: &AkortDaemon, role: &str, base: &str) {
        sql(
            daemon,
            "INSERT OR REPLACE INTO custom_role_bases (role_key, base_role, updated_at) VALUES (?1, ?2, 'now')",
            vec![role.to_owned(), base.to_owned()],
        )
        .await;
    }

    async fn class_of(daemon: &AkortDaemon, role: &str) -> Option<CanonicalRole> {
        let role = role.to_owned();
        daemon
            .query_ledger(move |conn| Ok(effective_role_class(conn, &role)))
            .await
            .expect("query")
    }

    fn error_of(result: &Value) -> &Value {
        &result["structuredContent"]["error"]
    }

    #[tokio::test]
    async fn e_error_json_carries_the_callers_client_request_id() {
        let rig = Rig::start("mcp-gw-e-error-id").await;
        let worker = rig
            .mint("agent-mcp-worker", "implementer", ids::MISSION_LIVE)
            .await;
        let supplied = akort_proto::new_request_id();
        let denied = rig
            .call(
                &worker,
                "akort.spawn_lead",
                json!({ "task": "x", "client_request_id": supplied }),
            )
            .await;
        assert_eq!(denied["isError"], json!(true), "{denied}");
        assert_eq!(error_of(&denied)["client_request_id"], json!(supplied));
        assert_eq!(denied["_meta"]["client_request_id"], json!(supplied));

        let minted = rig
            .call(&worker, "akort.spawn_lead", json!({ "task": "x" }))
            .await;
        let id = error_of(&minted)["client_request_id"]
            .as_str()
            .unwrap_or_else(|| panic!("a minted id is reported: {minted}"));
        akort_proto::parse_request_id("client_request_id", id).expect("minted id is a v7 uuid");
        assert_ne!(id, supplied);

        let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;
        let malformed = rig
            .call(
                &lead,
                "akort.plan_manage",
                json!({ "action": "list_nodes", "client_request_id": "not-a-uuid" }),
            )
            .await;
        assert_eq!(malformed["isError"], json!(true), "{malformed}");
        assert_eq!(error_of(&malformed)["code"], json!("INVALID_ARGUMENT"));
        assert!(error_of(&malformed)["client_request_id"].is_null());
        rig.stop().await;
    }

    #[tokio::test]
    async fn e_tool_results_rows_carry_session_gen_and_mcp_session_id() {
        let fake = Arc::new(FakeExternal::default());
        let pool =
            ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
        pool.register_server(
            ExternalMcpServerSpec::new(
                "docs",
                ExternalMcpTransport::StreamableHttp {
                    url: "http://127.0.0.1:1/cred/ws".into(),
                    headers: BTreeMap::new(),
                },
                "cred",
                "ws",
            )
            .with_allowed_roles(["lead"])
            .with_generation(1),
        )
        .expect("register");
        pool.bind_agent_scope("agent-mcp-lead", "cred", "ws")
            .expect("bind");
        let dir = ShortDir::new();
        let daemon = open_in(&dir);
        commit_external_server(&daemon, "docs", 1).await;
        let rig = Rig::serve(dir, daemon, pool).await;
        let lead = rig.mint("agent-mcp-lead", "lead", ids::MISSION_LIVE).await;
        sql(
            &rig.daemon,
            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
             VALUES (?1, '', 'provider', '', 'warm', 7)",
            vec!["agent-mcp-lead".to_owned()],
        )
        .await;

        let init = rig
            .post(
                Some(&lead),
                &[],
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            )
            .await;
        assert_eq!(init.status, 200, "{}", init.text());
        let sid = init.session_id();
        let call = rig
            .post(
                Some(&lead),
                &[("mcp-session-id", &sid)],
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                         "params": { "name": "ext__docs__lookup", "arguments": {} } }),
            )
            .await;
        assert_eq!(call.status, 200, "{}", call.text());
        assert_eq!(call.json()["result"]["isError"], json!(false));

        let rows = rig
            .daemon
            .query_ledger(|conn| {
                let mut stmt = conn
                    .prepare("SELECT agent_id, session_gen, mcp_session_id FROM tool_results")
                    .expect("prepare");
                Ok(stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<i64>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    })
                    .expect("query")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("rows"))
            })
            .await
            .expect("ledger");
        assert_eq!(
            rows,
            vec![("agent-mcp-lead".to_owned(), Some(7), Some(sid))]
        );
        rig.stop().await;
    }

    #[tokio::test]
    async fn e_custom_role_base_resolution_follows_d10() {
        let rig = Rig::start("mcp-gw-e-roles").await;
        let daemon = &rig.daemon;
        for role in ["with-base", "no-base", "bad-base", "root-base", "sub-base"] {
            configure_role(daemon, role).await;
        }
        set_base(daemon, "with-base", "implementer").await;
        set_base(daemon, "bad-base", "not-a-role").await;
        set_base(daemon, "root-base", "root").await;
        set_base(daemon, "sub-base", "sub_coordinator").await;
        set_base(daemon, "unconfigured", "implementer").await;

        assert_eq!(
            class_of(daemon, "with-base").await,
            Some(CanonicalRole::Implementer)
        );
        assert_eq!(
            class_of(daemon, "no-base").await,
            Some(CanonicalRole::Researcher)
        );
        for denied in [
            "bad-base",
            "root-base",
            "sub-base",
            "unknown",
            "unconfigured",
        ] {
            assert_eq!(class_of(daemon, denied).await, None, "{denied}");
        }
        assert_eq!(class_of(daemon, "lead").await, Some(CanonicalRole::Lead));
        rig.stop().await;
    }

    #[tokio::test]
    async fn e_tool_catalog_follows_the_custom_role_base_and_denies_an_invalid_one() {
        let rig = Rig::start("mcp-gw-e-catalog").await;
        let daemon = &rig.daemon;
        configure_role(daemon, "auditor").await;
        configure_role(daemon, "scribe").await;
        set_base(daemon, "auditor", "implementer").await;
        let auditor = rig
            .mint("agent-mcp-auditor", "auditor", ids::MISSION_LIVE)
            .await;
        let scribe = rig
            .mint("agent-mcp-scribe", "scribe", ids::MISSION_LIVE)
            .await;
        let implementer = rig
            .mint("agent-mcp-impl", "implementer", ids::MISSION_LIVE)
            .await;
        let researcher = rig
            .mint("agent-mcp-research", "researcher", ids::MISSION_LIVE)
            .await;

        assert_eq!(
            rig.tool_names(&auditor).await,
            rig.tool_names(&implementer).await
        );
        assert_eq!(
            rig.tool_names(&scribe).await,
            rig.tool_names(&researcher).await
        );

        set_base(daemon, "auditor", "root").await;
        let denied = rig
            .post(
                Some(&auditor),
                &[],
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            )
            .await;
        assert_eq!(denied.status, 403, "{}", denied.text());
        assert_eq!(
            denied.json()["error"]["data"]["akort_code"],
            json!("PERMISSION_DENIED")
        );
        rig.stop().await;
    }

    #[tokio::test]
    async fn scheduled_tasks_round_trip_over_uds_gateway() {
        let rig = Rig::start("mcp-gw-sched").await;
        let lead = rig.mint_role(CanonicalRole::Lead).await;
        let worker = rig.mint_role(CanonicalRole::Implementer).await;

        let created = rig
            .call(
                &lead,
                "akort.schedule_task",
                json!({
                    "title": "UDS nightly check",
                    "prompt": "Run nightly diagnostics",
                    "schedule": { "type": "cron", "expression": "0 3 * * *", "timezone": "UTC" },
                    "bind_to_current_thread": true,
                    "fresh_session": false,
                    "max_iterations": 10
                }),
            )
            .await;
        assert_eq!(created["isError"], json!(false), "{created}");
        let sc = &created["structuredContent"];
        let task_id = sc["scheduled_task_id"]
            .as_str()
            .expect("scheduled_task_id")
            .to_owned();
        assert_eq!(sc["project_id"], json!(ids::PROJECT_ATLAS));
        assert_eq!(sc["bound_mission_id"], json!(ids::MISSION_LIVE));
        assert_eq!(sc["enabled"], json!(true));
        assert!(sc["next_run_at_ms"].as_i64().is_some());
        assert!(sc["next_step"].is_object());

        let listed = rig
            .call(&lead, "akort.list_scheduled_tasks", json!({}))
            .await;
        assert_eq!(listed["isError"], json!(false), "{listed}");
        let tasks = listed["structuredContent"]["tasks"]
            .as_array()
            .expect("tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["id"], json!(task_id));
        assert_eq!(
            tasks[0]["schedule"],
            json!({ "type": "cron", "expression": "0 3 * * *", "timezone": "UTC" })
        );

        let updated = rig
            .call(
                &lead,
                "akort.schedule_task",
                json!({
                    "scheduled_task_id": task_id,
                    "title": "UDS nightly paused",
                    "enabled": false
                }),
            )
            .await;
        assert_eq!(updated["isError"], json!(false), "{updated}");
        assert_eq!(
            updated["structuredContent"]["title"],
            json!("UDS nightly paused")
        );
        assert_eq!(updated["structuredContent"]["enabled"], json!(false));

        let worker_list = rig
            .call(&worker, "akort.list_scheduled_tasks", json!({}))
            .await;
        assert_eq!(worker_list["isError"], json!(true), "{worker_list}");
        assert!(
            worker_list.to_string().contains("PERMISSION_DENIED"),
            "{worker_list}"
        );

        let deleted = rig
            .call(
                &lead,
                "akort.delete_scheduled_task",
                json!({ "scheduled_task_id": task_id }),
            )
            .await;
        assert_eq!(deleted["isError"], json!(false), "{deleted}");
        assert_eq!(deleted["structuredContent"]["deleted"], json!(true));
        assert_eq!(
            deleted["structuredContent"]["scheduled_task_id"],
            json!(task_id)
        );

        let after = rig
            .call(&lead, "akort.list_scheduled_tasks", json!({}))
            .await;
        assert_eq!(after["isError"], json!(false), "{after}");
        assert!(
            after["structuredContent"]["tasks"]
                .as_array()
                .expect("tasks")
                .is_empty()
        );

        rig.stop().await;
    }
}
