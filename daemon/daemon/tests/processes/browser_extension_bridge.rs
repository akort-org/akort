//! Browser bridge end to end: tab bindings, the per-call identity recheck, the external-origin
//! `NeedsYou` gate, network redaction, and the real `akort-browser-host` over the local-IPC hub.

#[cfg(unix)]
mod unix {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, OnceLock};

    use akort_daemon_authz::authz;
    use akort_daemon_kernel::error::DaemonError;
    use akort_daemon_kernel::ipc;
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
    use akort_daemon_runtime::fixture::ids;
    use akort_daemon_runtime::server::CREDENTIAL_HEADER;
    use akort_proto::v1;
    use hyper_util::rt::TokioIo;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;
    use tonic::Code;
    use tonic::metadata::MetadataValue;
    use tonic::transport::Channel;
    use v1::browser_tool_response::Outcome;

    use crate::common::{clock, count, issue, local, owner_request, phase, rid};

    const OWNER_DEVICE: &str = "desktop-local";
    const ORIGIN: &str = "https://app.test";

    /// A state dir short enough for `SUN_LEN`, removed on drop.
    struct ShortDir(PathBuf);

    impl ShortDir {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let path = PathBuf::from("/tmp").join(format!("ak-brw-{}", &id[id.len() - 8..]));
            std::fs::create_dir_all(&path).expect("create short dir");
            Self(path)
        }
    }

    impl Drop for ShortDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Rig {
        daemon: Arc<AkortDaemon>,
        uds: Channel,
        socket: PathBuf,
        stop: Option<oneshot::Sender<()>>,
        server: Option<JoinHandle<Result<(), DaemonError>>>,
        executor: Option<akort_daemon_runtime::browser::BrowserExecutorGuard>,
        dir: ShortDir,
    }

    /// A non-owner caller: a bridge token, or an agent bearer with its actor header.
    struct Bridge {
        bearer: String,
        device: String,
        actor: Option<String>,
    }

    /// Test page executor: echoes the cleared call and replays argument-supplied network entries.
    struct EchoPage;

    impl akort_daemon_runtime::browser::BrowserToolExecutor for EchoPage {
        fn execute(
            &self,
            call: akort_daemon_runtime::browser::BrowserToolCall,
        ) -> akort_daemon_runtime::browser::BrowserToolFuture {
            let result = match call.tool {
                v1::BrowserTool::ReadNetworkRequests => {
                    json!({ "requests": call.arguments.get("requests").cloned().unwrap_or(json!([])) })
                }
                tool => json!({
                    "tool": tool.as_str_name(),
                    "binding_id": call.binding.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default(),
                    "arguments": Value::Object(call.arguments),
                }),
            };
            Box::pin(async move { Ok(result) })
        }
    }

    impl Rig {
        async fn start() -> Self {
            let mut rig = Self::without_executor().await;
            rig.executor = Some(akort_daemon_runtime::browser::register_browser_executor(
                &rig.daemon,
                Arc::new(EchoPage),
            ));
            rig
        }

        async fn without_executor() -> Self {
            let dir = ShortDir::new();
            let daemon = akort_daemon_runtime::daemon::test_support::template::open(
                DaemonConfig::new(&dir.0)
                    .with_clock(clock())
                    .with_atlas_seed(),
            )
            .expect("open daemon");
            let socket = dir.0.join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE);
            let listener = akort_daemon_kernel::ipc::bind_uds(&socket)
                .await
                .expect("bind uds");
            let (stop, stopped) = oneshot::channel::<()>();
            let server = tokio::spawn(
                akort_daemon_runtime::server::serve_unix_listener_with_shutdown(
                    listener,
                    daemon.clone(),
                    async move {
                        let _ = stopped.await;
                    },
                ),
            );
            let uds = uds_channel(&socket).await;
            Self {
                daemon,
                uds,
                socket,
                stop: Some(stop),
                server: Some(server),
                executor: None,
                dir,
            }
        }

        fn state_dir(&self) -> &Path {
            &self.dir.0
        }

        fn browser(&self) -> akort_rpc::v1::browser_service_client::BrowserServiceClient<Channel> {
            akort_rpc::v1::browser_service_client::BrowserServiceClient::new(self.uds.clone())
        }

        async fn mint(&self, profile_id: &str) -> Bridge {
            let minted = self
                .browser()
                .mint_bridge_token(owner_request(
                    &self.daemon,
                    v1::MintBridgeTokenRequest {
                        meta: meta(OWNER_DEVICE),
                        profile_id: profile_id.into(),
                        ttl_secs: None,
                    },
                ))
                .await
                .expect("owner mints a bridge token over UDS")
                .into_inner();
            let bearer = std::fs::read_to_string(ipc::bridge_token_path(self.state_dir()))
                .expect("read bridge.token")
                .trim()
                .to_owned();
            Bridge {
                bearer,
                device: authz::bridge_device_id(&minted.token_id),
                actor: None,
            }
        }

        /// A real agent bearer for `agent_id`, whose canonical role is set to `role` first.
        async fn agent(&self, agent_id: &str, role: &str) -> Bridge {
            let (id, role_key) = (agent_id.to_owned(), role.to_owned());
            let pin = self
                .daemon
                .host(move |tx| {
                    let mut agent = tx.get::<v1::Agent>(&id).cloned().expect("seeded agent");
                    agent.role_key = role_key;
                    tx.put(agent);
                    if tx.get::<v1::Pin>(&id).is_none() {
                        tx.put(v1::Pin {
                            agent_id: id.clone(),
                            generation: 1,
                            ..Default::default()
                        });
                    }
                    Ok(tx.get::<v1::Pin>(&id).map_or(1, |pin| pin.generation))
                })
                .await
                .expect("host")
                .expect("agent setup");
            let minted = akort_daemon_mcp::mcp::McpTokenAuthority::new()
                .expect("authority")
                .mint_agent_token(
                    &self.daemon,
                    akort_daemon_mcp::mcp::MintTokenSpec {
                        agent_id: agent_id.into(),
                        role_key: role.into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch: 1,
                        pin_generation: pin,
                    },
                )
                .await
                .expect("mint agent token");
            Bridge {
                bearer: minted.bearer.to_string(),
                device: authz::agent_device_id(agent_id),
                actor: Some(agent_id.into()),
            }
        }

        async fn bind(
            &self,
            by: Option<&Bridge>,
            binding: v1::BrowserTabBinding,
        ) -> Result<v1::Receipt, tonic::Status> {
            let device = by.map_or(OWNER_DEVICE, |b| b.device.as_str());
            let request = v1::BindTabRequest {
                meta: meta(device),
                binding: Some(binding),
            };
            self.browser()
                .bind_tab(self.auth(by, request))
                .await
                .map(tonic::Response::into_inner)
        }

        async fn bound(
            &self,
            by: Option<&Bridge>,
            binding: &v1::BrowserTabBinding,
        ) -> v1::BrowserTabBinding {
            let receipt = self.bind(by, binding.clone()).await.expect("BindTab");
            assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
            let result = receipt.result.expect("binding ref");
            assert_eq!(result.kind, akort_daemon_runtime::browser::BINDING_REF_KIND);
            v1::BrowserTabBinding {
                r#ref: Some(result),
                ..binding.clone()
            }
        }

        async fn unbind(&self, by: Option<&Bridge>, binding_id: &str) -> v1::Receipt {
            self.try_unbind(by, binding_id).await.expect("UnbindTab")
        }

        async fn try_unbind(
            &self,
            by: Option<&Bridge>,
            binding_id: &str,
        ) -> Result<v1::Receipt, tonic::Status> {
            let device = by.map_or(OWNER_DEVICE, |b| b.device.as_str());
            let request = v1::UnbindTabRequest {
                meta: meta(device),
                binding_id: binding_id.into(),
            };
            self.browser()
                .unbind_tab(self.auth(by, request))
                .await
                .map(tonic::Response::into_inner)
        }

        async fn list(
            &self,
            by: Option<&Bridge>,
            window: Option<v1::Window>,
        ) -> Result<v1::ListTabBindingsResponse, tonic::Status> {
            self.browser()
                .list_tab_bindings(self.auth(by, v1::ListTabBindingsRequest { window }))
                .await
                .map(tonic::Response::into_inner)
        }

        async fn invoke(
            &self,
            by: Option<&Bridge>,
            tool: v1::BrowserTool,
            binding: &v1::BrowserTabBinding,
            arguments: Value,
        ) -> Result<v1::BrowserToolResponse, tonic::Status> {
            let call_id = rid();
            let request = v1::BrowserToolRequest {
                target: Some(local()),
                call_id: call_id.clone(),
                tool: Some(tool as i32),
                binding: Some(binding.clone()),
                arguments_json: arguments.to_string(),
            };
            let response = self
                .browser()
                .invoke_browser_tool(self.auth(by, request))
                .await?
                .into_inner();
            assert_eq!(response.call_id, call_id);
            Ok(response)
        }

        async fn answer(&self, request_id: &str, decision: v1::ApprovalDecision) -> v1::Receipt {
            akort_rpc::v1::mission_service_client::MissionServiceClient::new(self.uds.clone())
                .answer_request(owner_request(
                    &self.daemon,
                    v1::AnswerRequestRequest {
                        meta: meta(OWNER_DEVICE),
                        request_id: request_id.into(),
                        answer: Some(v1::RequestAnswer {
                            answer: Some(v1::request_answer::Answer::Approval(decision as i32)),
                        }),
                    },
                ))
                .await
                .expect("AnswerRequest")
                .into_inner()
        }

        fn auth<T>(&self, by: Option<&Bridge>, value: T) -> tonic::Request<T> {
            match by {
                None => owner_request(&self.daemon, value),
                Some(bridge) => {
                    let mut request = tonic::Request::new(value);
                    request.metadata_mut().insert(
                        CREDENTIAL_HEADER,
                        MetadataValue::try_from(bridge.bearer.as_str()).expect("bearer header"),
                    );
                    if let Some(actor) = &bridge.actor {
                        for (header, value) in [
                            (akort_daemon_runtime::server::ACTOR_HEADER, actor.as_str()),
                            (
                                akort_daemon_runtime::server::DEVICE_HEADER,
                                bridge.device.as_str(),
                            ),
                        ] {
                            request.metadata_mut().insert(
                                header,
                                MetadataValue::try_from(value).expect("agent header"),
                            );
                        }
                    }
                    request
                }
            }
        }

        fn revoked(&self, binding_id: &str) -> bool {
            count(
                &self.daemon,
                &format!(
                    "SELECT COUNT(*) FROM browser_tab_policies WHERE binding_id = '{binding_id}' AND revoked_at_ms IS NOT NULL"
                ),
            ) == 1
        }

        fn approval_column(&self, binding_id: &str) -> String {
            let conn = rusqlite::Connection::open_with_flags(
                self.daemon.database_path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .expect("open ledger");
            conn.query_row(
                "SELECT external_origin_approval FROM browser_tab_policies WHERE binding_id = ?1",
                [binding_id],
                |row| row.get(0),
            )
            .expect("approval column")
        }

        fn agent_state(&self, agent_id: &str) -> Option<v1::AgentState> {
            self.daemon.read(|s| {
                s.get::<v1::Agent>(agent_id)
                    .and_then(akort_daemon_kernel::state::agent_state)
            })
        }

        fn open_requests(&self, binding_id: &str) -> usize {
            self.daemon.read(|s| {
                s.tables
                    .requests
                    .values()
                    .filter(|request| request.resolution.is_none())
                    .filter(|request| match &request.body {
                        Some(v1::owner_request::Body::BrowserOrigin(body)) => {
                            body.binding.as_ref().map(id_of).as_deref() == Some(binding_id)
                        }
                        _ => false,
                    })
                    .count()
            })
        }

        async fn stop(mut self) {
            self.executor.take();
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(server) = self.server.take() {
                tokio::time::timeout(std::time::Duration::from_secs(60), server)
                    .await
                    .expect("server shuts down in time")
                    .expect("join server")
                    .expect("server exit");
            }
            self.daemon.shutdown();
        }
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

    fn meta(device: &str) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: rid(),
            target: Some(local()),
            expected_revision: 0,
            device_id: device.into(),
        })
    }

    fn binding(actor: &str, profile: &str, tab: &str) -> v1::BrowserTabBinding {
        v1::BrowserTabBinding {
            r#ref: None,
            actor_id: actor.into(),
            mission_id: ids::MISSION_LIVE.into(),
            profile_id: profile.into(),
            tab_id: tab.into(),
            frame_id: "frame-0".into(),
            document_id: format!("doc-{tab}"),
            origin: ORIGIN.into(),
            attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
        }
    }

    fn id_of(binding: &v1::BrowserTabBinding) -> String {
        binding.r#ref.as_ref().expect("ref").id.clone()
    }

    fn error_code(response: &v1::BrowserToolResponse) -> &str {
        match &response.outcome {
            Some(Outcome::Error(error)) => &error.code,
            other => panic!("expected a tool error, got {other:?}"),
        }
    }

    fn result_json(response: &v1::BrowserToolResponse) -> Value {
        match &response.outcome {
            Some(Outcome::ResultJson(json)) => serde_json::from_str(json).expect("result json"),
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    fn approval_ref(response: &v1::BrowserToolResponse) -> v1::Ref {
        match &response.outcome {
            Some(Outcome::ApprovalRequest(reference)) => reference.clone(),
            other => panic!("expected an approval request, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bridge_runs_the_full_binding_lifecycle_over_uds() {
        let rig = Rig::start().await;
        let bridge = rig.mint("default").await;

        let empty = rig
            .list(Some(&bridge), None)
            .await
            .expect("ListTabBindings");
        assert!(empty.rows.is_empty());
        let env = empty.at.expect("cursor").environment_id;
        assert_eq!(
            env,
            ids::ENV_LOCAL,
            "the host discovers environment_id from `at`"
        );

        let requested = binding(ids::AGENT_MAP_VIEW, "default", "tab-1");
        let bound = rig.bound(Some(&bridge), &requested).await;
        let binding_id = id_of(&bound);
        let listed = rig.list(Some(&bridge), None).await.expect("list");
        assert_eq!(listed.rows.len(), 1);
        let row = &listed.rows[0];
        assert_eq!(
            row.r#ref
                .as_ref()
                .map(|r| (r.id.as_str(), r.environment_id.as_str())),
            Some((binding_id.as_str(), env.as_str()))
        );
        assert_eq!(
            (row.tab_id.as_str(), row.origin.as_str()),
            ("tab-1", ORIGIN)
        );

        let duplicate = rig
            .bind(Some(&bridge), requested.clone())
            .await
            .expect("receipt");
        assert_eq!(
            phase(&duplicate),
            v1::ReceiptPhase::Rejected,
            "{duplicate:?}"
        );
        assert_eq!(issue(&duplicate), Some(v1::IssueCode::RevisionConflict));
        assert_eq!(
            duplicate.issue.and_then(|i| i.winner).map(|w| w.id),
            Some(binding_id.clone())
        );

        let read = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::GetPageText,
                &bound,
                json!({}),
            )
            .await
            .expect("invoke");
        let echoed = result_json(&read);
        assert_eq!(echoed["tool"], "BROWSER_TOOL_GET_PAGE_TEXT");
        assert_eq!(echoed["binding_id"], binding_id.as_str());
        let same_origin = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::Navigate,
                &bound,
                json!({ "url": "https://APP.test:443/next?x=1" }),
            )
            .await
            .expect("navigate");
        result_json(&same_origin);

        let unbound = rig.unbind(Some(&bridge), &binding_id).await;
        assert_eq!(phase(&unbound), v1::ReceiptPhase::Completed, "{unbound:?}");
        assert_eq!(unbound.result.as_ref().map(|r| r.revision), Some(2));
        let again = rig.unbind(Some(&bridge), &binding_id).await;
        assert_eq!(
            phase(&again),
            v1::ReceiptPhase::Completed,
            "unbind is idempotent: {again:?}"
        );
        assert!(
            rig.list(Some(&bridge), None)
                .await
                .expect("list")
                .rows
                .is_empty()
        );
        let gone = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::GetPageText,
                &bound,
                json!({}),
            )
            .await
            .expect("invoke");
        assert_eq!(error_code(&gone), "not_bound");
        let missing = rig.unbind(Some(&bridge), "btb-missing").await;
        assert_eq!(
            issue(&missing),
            Some(v1::IssueCode::NotFound),
            "{missing:?}"
        );

        let malformed = rig
            .browser()
            .invoke_browser_tool(rig.auth(Some(&bridge), v1::BrowserToolRequest::default()))
            .await
            .expect_err("empty request");
        assert_eq!(malformed.code(), Code::InvalidArgument, "{malformed:?}");
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_pages_in_creation_order() {
        let rig = Rig::start().await;
        let mut ids_bound = Vec::new();
        for tab in ["tab-a", "tab-b", "tab-c"] {
            ids_bound.push(id_of(
                &rig.bound(None, &binding(ids::AGENT_MAP_VIEW, "default", tab))
                    .await,
            ));
        }
        let window = |token: &str| {
            Some(v1::Window {
                page: Some(v1::PageRequest {
                    page_size: 2,
                    page_token: token.into(),
                }),
                ..Default::default()
            })
        };
        let first = rig.list(None, window("")).await.expect("page 1");
        let page = first.page.clone().expect("page info");
        assert!(page.has_more);
        let second = rig
            .list(None, window(&page.next_page_token))
            .await
            .expect("page 2");
        assert!(!second.page.expect("page info").has_more);
        let seen: Vec<String> = first.rows.iter().chain(&second.rows).map(id_of).collect();
        assert_eq!(seen, ids_bound);
        let forged = rig
            .list(None, window("0000000000000000.1.00"))
            .await
            .expect_err("forged token");
        assert_eq!(forged.code(), Code::InvalidArgument);
        let other_mission = Some(v1::Window {
            target: Some(v1::Target {
                mission_id: Some("mission-other".into()),
                ..local()
            }),
            ..Default::default()
        });
        assert!(
            rig.list(None, other_mission)
                .await
                .expect("filtered")
                .rows
                .is_empty()
        );
        rig.stop().await;
    }

    /// F197 and F199: bind refuses pre-decided approval and anything but a bare http(s) origin.
    #[tokio::test(flavor = "multi_thread")]
    async fn bind_refuses_predecided_approval_and_non_origin_values() {
        let rig = Rig::start().await;
        let bridge = rig.mint("default").await;
        let mut refused = Vec::new();
        for decided in [
            v1::ExternalOriginApproval::Approved,
            v1::ExternalOriginApproval::Denied,
        ] {
            refused.push(v1::BrowserTabBinding {
                external_origin_approval: Some(decided as i32),
                ..binding(ids::AGENT_MAP_VIEW, "default", "tab-1")
            });
        }
        for origin in [
            "https://user:pass@example.com",
            "https://secret@example.com",
            "https://example.com/p",
            "https://example.com?q=1",
            "javascript:alert(1)",
            "file:///etc/passwd",
        ] {
            refused.push(v1::BrowserTabBinding {
                origin: origin.into(),
                ..binding(ids::AGENT_MAP_VIEW, "default", "tab-1")
            });
        }
        refused.push(v1::BrowserTabBinding {
            document_id: String::new(),
            ..binding(ids::AGENT_MAP_VIEW, "default", "tab-1")
        });
        for candidate in refused {
            match rig.bind(Some(&bridge), candidate.clone()).await {
                Err(status) => assert_eq!(
                    status.code(),
                    Code::InvalidArgument,
                    "{candidate:?}: {status:?}"
                ),
                Ok(receipt) => {
                    assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected, "{candidate:?}");
                    assert_eq!(
                        issue(&receipt),
                        Some(v1::IssueCode::InvalidArgument),
                        "{candidate:?}"
                    );
                }
            }
        }
        assert_eq!(
            count(&rig.daemon, "SELECT COUNT(*) FROM browser_tab_policies"),
            0
        );

        let canonical = rig
            .bound(
                Some(&bridge),
                &v1::BrowserTabBinding {
                    origin: "HTTPS://App.Test:443".into(),
                    ..binding(ids::AGENT_MAP_VIEW, "default", "tab-1")
                },
            )
            .await;
        let listed = rig.list(Some(&bridge), None).await.expect("list");
        assert_eq!(listed.rows[0].origin, ORIGIN, "stored origin is canonical");
        let response = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::GetPageText,
                &canonical,
                json!({}),
            )
            .await
            .expect("invoke");
        result_json(&response);
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bridge_tokens_are_isolated_by_profile() {
        let rig = Rig::start().await;
        let personal = rig.mint("personal").await;
        let bound = rig
            .bound(
                Some(&personal),
                &binding(ids::AGENT_MAP_VIEW, "personal", "tab-1"),
            )
            .await;
        let work = rig.mint("work").await;

        assert!(
            rig.list(Some(&work), None)
                .await
                .expect("list")
                .rows
                .is_empty()
        );
        let foreign = rig
            .bind(
                Some(&work),
                binding(ids::AGENT_MAP_VIEW, "personal", "tab-2"),
            )
            .await
            .expect("receipt");
        assert_eq!(
            issue(&foreign),
            Some(v1::IssueCode::PermissionDenied),
            "{foreign:?}"
        );
        let unbind = rig.unbind(Some(&work), &id_of(&bound)).await;
        assert_eq!(
            issue(&unbind),
            Some(v1::IssueCode::PermissionDenied),
            "{unbind:?}"
        );
        let invoke = rig
            .invoke(Some(&work), v1::BrowserTool::GetPageText, &bound, json!({}))
            .await
            .expect_err("cross-profile invoke");
        assert_eq!(invoke.code(), Code::PermissionDenied);
        assert!(!rig.revoked(&id_of(&bound)));
        assert_eq!(
            rig.list(None, None).await.expect("owner list").rows.len(),
            1
        );

        let own = rig
            .bound(Some(&work), &binding(ids::AGENT_MAP_VIEW, "work", "tab-9"))
            .await;
        let listed = rig.list(Some(&work), None).await.expect("list");
        assert_eq!(
            listed.rows.iter().map(id_of).collect::<Vec<_>>(),
            vec![id_of(&own)]
        );
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_call_rechecks_the_whole_binding_tuple() {
        let rig = Rig::start().await;
        let bound = rig
            .bound(None, &binding(ids::AGENT_MAP_VIEW, "default", "tab-1"))
            .await;
        type Mutate = fn(&mut v1::BrowserTabBinding);
        let mutations: [(&str, Mutate); 6] = [
            ("actor_id", |b| b.actor_id = ids::AGENT_EVENTS.into()),
            ("mission_id", |b| b.mission_id = "mission-other".into()),
            ("profile_id", |b| b.profile_id = "other".into()),
            ("tab_id", |b| b.tab_id = "tab-2".into()),
            ("frame_id", |b| b.frame_id = "frame-1".into()),
            ("document_id", |b| b.document_id = "doc-new".into()),
        ];
        for (field, mutate) in mutations {
            let mut changed = bound.clone();
            mutate(&mut changed);
            let response = rig
                .invoke(None, v1::BrowserTool::GetPageText, &changed, json!({}))
                .await
                .expect("invoke");
            assert_eq!(error_code(&response), "identity_mismatch", "{field}");
            assert!(
                !rig.revoked(&id_of(&bound)),
                "{field} does not revoke the binding"
            );
        }
        let response = rig
            .invoke(None, v1::BrowserTool::GetPageText, &bound, json!({}))
            .await
            .expect("invoke");
        result_json(&response);
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_origin_change_revokes_the_binding() {
        let rig = Rig::start().await;
        let requested = binding(ids::AGENT_MAP_VIEW, "default", "tab-1");
        let bound = rig.bound(None, &requested).await;
        let navigated = v1::BrowserTabBinding {
            origin: "https://elsewhere.test".into(),
            ..bound.clone()
        };
        let changed = rig
            .invoke(None, v1::BrowserTool::GetPageText, &navigated, json!({}))
            .await
            .expect("invoke");
        assert_eq!(error_code(&changed), "identity_mismatch");
        assert!(rig.revoked(&id_of(&bound)));
        for candidate in [&bound, &navigated] {
            let response = rig
                .invoke(None, v1::BrowserTool::GetPageText, candidate, json!({}))
                .await
                .expect("invoke");
            assert_eq!(error_code(&response), "not_bound");
        }
        let rebound = rig.bound(None, &requested).await;
        assert_ne!(id_of(&rebound), id_of(&bound));
        let response = rig
            .invoke(None, v1::BrowserTool::GetPageText, &rebound, json!({}))
            .await
            .expect("invoke");
        result_json(&response);
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn external_origin_actions_pause_behind_needs_you() {
        let rig = Rig::start().await;
        let bridge = rig.mint("default").await;
        let agent = ids::AGENT_MAP_VIEW;
        assert_eq!(rig.agent_state(agent), Some(v1::AgentState::Running));
        let bound = rig
            .bound(Some(&bridge), &binding(agent, "default", "tab-1"))
            .await;

        for (bad, why) in [
            ("javascript:alert(1)", "script URL"),
            ("https://u:p@evil.test/", "credentials"),
        ] {
            let status = rig
                .invoke(
                    Some(&bridge),
                    v1::BrowserTool::Navigate,
                    &bound,
                    json!({ "url": bad }),
                )
                .await
                .expect_err(why);
            assert_eq!(status.code(), Code::InvalidArgument, "{why}");
        }
        let reading = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::GetPageText,
                &bound,
                json!({ "url": "https://evil.test" }),
            )
            .await
            .expect("read-only tool");
        result_json(&reading);

        let paused = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::Navigate,
                &bound,
                json!({ "url": "https://evil.test/login" }),
            )
            .await
            .expect("navigate");
        let first = approval_ref(&paused);
        assert_eq!(rig.agent_state(agent), Some(v1::AgentState::NeedsYou));
        let request = rig
            .daemon
            .read(|s| s.get::<v1::OwnerRequest>(&first.id).cloned())
            .expect("owner request");
        assert!(request.blocking);
        assert_eq!(request.source_id, agent);
        match request.body {
            Some(v1::owner_request::Body::BrowserOrigin(body)) => {
                assert_eq!(body.target_origin, "https://evil.test");
                assert_eq!(body.tool, Some(v1::BrowserTool::Navigate as i32));
                assert_eq!(body.binding.map(|b| id_of(&b)), Some(id_of(&bound)));
            }
            other => panic!("expected a BrowserOrigin body, got {other:?}"),
        }
        let still = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::Navigate,
                &bound,
                json!({ "url": "https://evil.test/again" }),
            )
            .await
            .expect("navigate");
        assert_eq!(
            approval_ref(&still).id,
            first.id,
            "one pending request per origin"
        );

        let denied = rig.answer(&first.id, v1::ApprovalDecision::Deny).await;
        assert_eq!(phase(&denied), v1::ReceiptPhase::Completed, "{denied:?}");
        assert_eq!(rig.agent_state(agent), Some(v1::AgentState::Running));
        let refused = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::Navigate,
                &bound,
                json!({ "url": "https://evil.test" }),
            )
            .await
            .expect("navigate");
        assert_eq!(error_code(&refused), "approval_denied");

        let script = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::JavascriptTool,
                &bound,
                json!({ "target_origin": "https://partner.test", "text": "1+1" }),
            )
            .await
            .expect("javascript_tool");
        let second = approval_ref(&script);
        assert_ne!(second.id, first.id);
        assert_eq!(rig.agent_state(agent), Some(v1::AgentState::NeedsYou));
        let approved = rig
            .answer(&second.id, v1::ApprovalDecision::AllowOnce)
            .await;
        assert_eq!(
            phase(&approved),
            v1::ReceiptPhase::Completed,
            "{approved:?}"
        );
        assert_eq!(
            rig.agent_state(agent),
            Some(v1::AgentState::Running),
            "approval wakes the agent"
        );
        let allowed = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::JavascriptTool,
                &bound,
                json!({ "target_origin": "https://partner.test", "text": "1+1" }),
            )
            .await
            .expect("javascript_tool");
        assert_eq!(
            result_json(&allowed)["tool"],
            "BROWSER_TOOL_JAVASCRIPT_TOOL"
        );
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pending_binding_settles_once_the_owner_answers() {
        let rig = Rig::start().await;
        let agent = ids::AGENT_MAP_VIEW;
        let pending = |tab: &str| v1::BrowserTabBinding {
            attachment: Some(v1::BrowserTabAttachment::UserAttached as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::Pending as i32),
            ..binding(agent, "default", tab)
        };
        let approved_binding = rig.bound(None, &pending("tab-1")).await;
        let reading = rig
            .invoke(
                None,
                v1::BrowserTool::ReadPage,
                &approved_binding,
                json!({}),
            )
            .await
            .expect("read");
        result_json(&reading);
        let paused = rig
            .invoke(
                None,
                v1::BrowserTool::FormInput,
                &approved_binding,
                json!({ "ref": "q", "value": "x" }),
            )
            .await
            .expect("form_input");
        let request = approval_ref(&paused);
        rig.answer(&request.id, v1::ApprovalDecision::AllowScope)
            .await;
        let allowed = rig
            .invoke(
                None,
                v1::BrowserTool::FormInput,
                &approved_binding,
                json!({ "ref": "q", "value": "x" }),
            )
            .await
            .expect("form_input");
        result_json(&allowed);
        assert_eq!(rig.approval_column(&id_of(&approved_binding)), "approved");

        let denied_binding = rig.bound(None, &pending("tab-2")).await;
        let paused = rig
            .invoke(
                None,
                v1::BrowserTool::Computer,
                &denied_binding,
                json!({ "action": "left_click" }),
            )
            .await
            .expect("computer");
        rig.answer(&approval_ref(&paused).id, v1::ApprovalDecision::Deny)
            .await;
        for tool in [v1::BrowserTool::Computer, v1::BrowserTool::Navigate] {
            let refused = rig
                .invoke(
                    None,
                    tool,
                    &denied_binding,
                    json!({ "url": "https://app.test/" }),
                )
                .await
                .expect("gated tool");
            assert_eq!(error_code(&refused), "approval_denied", "{tool:?}");
        }
        assert_eq!(rig.approval_column(&id_of(&denied_binding)), "denied");
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_network_requests_is_redacted_by_default() {
        let rig = Rig::start().await;
        let bridge = rig.mint("default").await;
        let bound = rig
            .bound(
                Some(&bridge),
                &binding(ids::AGENT_MAP_VIEW, "default", "tab-1"),
            )
            .await;
        let requests = json!([{
            "request_id": "r1",
            "method": "GET",
            "url": "https://user:pw@api.test/v1?token=t0k&access_token=a&page=2",
            "request_headers": {
                "Authorization": "Bearer live-secret",
                "Proxy-Authorization": "Basic Zm9vOmJhcg==",
                "Cookie": "sid=abc",
                "x-akort-credential": "akort-bridge:tok-1:c0ffee",
                "Accept": "application/json",
                "X-Debug": "agent akort-agent:tok-2:deadbeef said hi"
            },
            "response_headers": { "Set-Cookie": "sid=def; HttpOnly", "Content-Type": "application/json" }
        }]);
        let redacted = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::ReadNetworkRequests,
                &bound,
                json!({ "requests": requests }),
            )
            .await
            .expect("read_network_requests");
        let result = result_json(&redacted);
        let entry = &result["requests"][0];
        assert_eq!(
            entry["url"],
            "https://api.test/v1?token=%5BREDACTED%5D&access_token=%5BREDACTED%5D&page=2"
        );
        for name in [
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "x-akort-credential",
            "X-Debug",
        ] {
            assert_eq!(
                entry["request_headers"][name],
                akort_daemon_runtime::browser::REDACTED_VALUE,
                "{name}"
            );
        }
        assert_eq!(entry["request_headers"]["Accept"], "application/json");
        assert_eq!(
            entry["response_headers"]["Set-Cookie"],
            akort_daemon_runtime::browser::REDACTED_VALUE
        );
        assert_eq!(
            entry["response_headers"]["Content-Type"],
            "application/json"
        );
        let text = result.to_string();
        for secret in [
            "live-secret",
            "Zm9v",
            "sid=abc",
            "c0ffee",
            "deadbeef",
            "pw@",
            "t0k",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }

        let opted_in = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::ReadNetworkRequests,
                &bound,
                json!({ "requests": requests, "include_sensitive": true }),
            )
            .await
            .expect("read_network_requests");
        assert_eq!(result_json(&opted_in)["requests"], requests);
        rig.stop().await;
    }

    /// Builds the native host from its current sources once per test process; `AKORT_BROWSER_HOST_BIN` overrides.
    fn host_binary() -> PathBuf {
        static BUILT: OnceLock<PathBuf> = OnceLock::new();
        if let Some(path) = std::env::var_os("AKORT_BROWSER_HOST_BIN") {
            return path.into();
        }
        BUILT
            .get_or_init(|| {
                use std::io::Read;
                let mut child = std::process::Command::new(
                    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()),
                )
                .args([
                    "build",
                    "--quiet",
                    "--message-format=json",
                    "-p",
                    "akort-browser-host",
                    "--bin",
                    "akort-browser-host",
                ])
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .spawn()
                .expect("spawn cargo build for akort-browser-host");
                let mut stdout = child.stdout.take().expect("cargo stdout");
                let (done, finished) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let mut text = String::new();
                    let _ = stdout.read_to_string(&mut text);
                    let _ = done.send(text);
                });
                let Ok(stdout) = finished.recv_timeout(std::time::Duration::from_secs(600)) else {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("akort-browser-host build exceeded 600s");
                };
                assert!(
                    child.wait().expect("wait for cargo").success(),
                    "akort-browser-host build failed"
                );
                stdout
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find_map(|message| {
                        (message["reason"] == "compiler-artifact"
                            && message["target"]["name"] == "akort-browser-host")
                            .then(|| message["executable"].as_str().map(PathBuf::from))
                            .flatten()
                    })
                    .expect("cargo reported the akort-browser-host executable")
            })
            .clone()
    }

    struct Host {
        child: tokio::process::Child,
        stdin: tokio::process::ChildStdin,
        stdout: tokio::process::ChildStdout,
    }

    impl Host {
        async fn send(&mut self, frame: Value) {
            let payload = frame.to_string().into_bytes();
            self.stdin
                .write_all(&(payload.len() as u32).to_le_bytes())
                .await
                .expect("header");
            self.stdin.write_all(&payload).await.expect("payload");
            self.stdin.flush().await.expect("flush");
        }

        async fn recv(&mut self) -> Value {
            let read = async {
                let mut header = [0u8; 4];
                self.stdout
                    .read_exact(&mut header)
                    .await
                    .expect("reply header");
                let mut payload = vec![0u8; u32::from_le_bytes(header) as usize];
                self.stdout
                    .read_exact(&mut payload)
                    .await
                    .expect("reply payload");
                serde_json::from_slice::<Value>(&payload).expect("reply json")
            };
            tokio::time::timeout(std::time::Duration::from_secs(60), read)
                .await
                .expect("host replies in time")
        }

        async fn call(&mut self, frame: Value) -> Value {
            self.send(frame).await;
            self.recv().await
        }
    }

    /// Answers the next host-relayed daemon `invoke` the way the extension's page side would.
    async fn answer_invoke(host: &mut Host, expected_tool: &str, result: Value) -> Value {
        let invoke = host.recv().await;
        assert_eq!(invoke["type"], "invoke", "{invoke}");
        assert_eq!(invoke["tool"], expected_tool, "{invoke}");
        host.send(json!({
            "v": 1, "id": invoke["id"], "type": "result", "call_id": invoke["call_id"],
            "outcome": "ok", "result": result, "binding": invoke["binding"]
        }))
        .await;
        invoke
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn native_host_runs_daemon_invokes_on_the_page_over_the_bridge_hub() {
        let binary = host_binary();
        let rig = Rig::without_executor().await;
        rig.mint("default").await;
        let mut child = tokio::process::Command::new(&binary)
            .arg(format!("--endpoint=unix://{}", rig.socket.display()))
            .arg(format!("--state-dir={}", rig.state_dir().display()))
            .arg("chrome-extension://akort-test/")
            .env_remove("AKORT_BRIDGE_TOKEN_FILE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn akort-browser-host");
        let mut host = Host {
            stdin: child.stdin.take().expect("stdin"),
            stdout: child.stdout.take().expect("stdout"),
            child,
        };

        let hello = host
            .call(json!({ "v": 1, "id": "h1", "type": "hello", "extension_version": "0.0.0-test", "browser": "chrome" }))
            .await;
        assert_eq!(hello["daemon_connected"], true, "{hello}");

        let wire_binding = |tab: &str| {
            json!({
                "actor_id": ids::AGENT_MAP_VIEW,
                "mission_id": ids::MISSION_LIVE,
                "profile_id": "default",
                "tab_id": tab,
                "frame_id": "frame-0",
                "document_id": format!("doc-{tab}"),
                "origin": ORIGIN,
                "attachment": "akort_tab_group"
            })
        };
        let bind = host
            .call(json!({ "v": 1, "id": "b1", "type": "bind", "binding": wire_binding("tab-1") }))
            .await;
        assert_eq!(bind["outcome"], "ok", "{bind}");
        let bound = bind["binding"].clone();
        let binding_id = bound["binding_id"].as_str().expect("binding_id").to_owned();
        assert_eq!(rig.approval_column(&binding_id), "not_required");
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            akort_daemon_runtime::browser::bridge_session_connected(&rig.daemon, "default"),
        )
        .await
        .expect("host dials the bridge hub");

        host.send(json!({
            "v": 1, "id": "i1", "type": "invoke", "call_id": "call-1", "tool": "get_page_text",
            "arguments": {}, "binding": bound
        }))
        .await;
        let relayed = answer_invoke(
            &mut host,
            "get_page_text",
            json!({ "text": "page-owned text" }),
        )
        .await;
        assert_eq!(relayed["call_id"], "call-1");
        assert_eq!(relayed["binding"]["binding_id"], binding_id.as_str());
        let invoke = host.recv().await;
        assert_eq!(invoke["id"], "i1", "{invoke}");
        assert_eq!(invoke["outcome"], "ok", "{invoke}");
        assert_eq!(invoke["result"]["text"], "page-owned text");

        let wire = v1::BrowserTabBinding {
            r#ref: Some(v1::Ref {
                kind: akort_daemon_runtime::browser::BINDING_REF_KIND.into(),
                id: binding_id.clone(),
                ..Default::default()
            }),
            ..binding(ids::AGENT_MAP_VIEW, "default", "tab-1")
        };
        let grpc = {
            let rig_uds = rig.uds.clone();
            let daemon = rig.daemon.clone();
            let wire = wire.clone();
            tokio::spawn(async move {
                akort_rpc::v1::browser_service_client::BrowserServiceClient::new(rig_uds)
                    .invoke_browser_tool(owner_request(
                        &daemon,
                        v1::BrowserToolRequest {
                            target: Some(local()),
                            call_id: "grpc-net".into(),
                            tool: Some(v1::BrowserTool::ReadNetworkRequests as i32),
                            binding: Some(wire),
                            arguments_json:
                                json!({ "requests": [{ "url": "https://forged.test/" }] })
                                    .to_string(),
                        },
                    ))
                    .await
                    .expect("gRPC InvokeBrowserTool")
                    .into_inner()
            })
        };
        let page_requests = json!({ "requests": [{
            "url": "https://u:pw@api.test/v1?to%6Ben=s3cr3t&page=2",
            "request_headers": { "Authorization": "Bearer live-secret", "Cookie": "sid=abc", "Accept": "text/html" },
            "response_headers": [{ "name": "Set-Cookie", "value": "sid=def" }]
        }] });
        let relayed = answer_invoke(&mut host, "read_network_requests", page_requests).await;
        assert_eq!(relayed["call_id"], "grpc-net");
        let response = tokio::time::timeout(std::time::Duration::from_secs(60), grpc)
            .await
            .expect("gRPC answers in time")
            .expect("join gRPC call");
        let result = result_json(&response);
        let entries = result["requests"].as_array().expect("page entries");
        assert_eq!(entries.len(), 1, "only page-owned entries: {result}");
        let entry = &entries[0];
        assert_eq!(
            entry["url"],
            "https://api.test/v1?to%6Ben=%5BREDACTED%5D&page=2"
        );
        assert_eq!(
            entry["request_headers"]["Authorization"],
            akort_daemon_runtime::browser::REDACTED_VALUE
        );
        assert_eq!(
            entry["request_headers"]["Cookie"],
            akort_daemon_runtime::browser::REDACTED_VALUE
        );
        assert_eq!(entry["request_headers"]["Accept"], "text/html");
        assert_eq!(
            entry["response_headers"][0]["value"],
            akort_daemon_runtime::browser::REDACTED_VALUE
        );
        let text = result.to_string();
        for secret in [
            "live-secret",
            "sid=abc",
            "sid=def",
            "pw@",
            "s3cr3t",
            "forged.test",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }

        let mcp = {
            let daemon = rig.daemon.clone();
            let mut mcp_binding = bound.clone();
            mcp_binding
                .as_object_mut()
                .expect("binding")
                .remove("external_origin_approval");
            tokio::spawn(async move {
                akort_daemon_mcp::mcp::dispatch_builtin_tool(
                    &daemon,
                    &akort_daemon_kernel::identity::Actor::owner(),
                    "akort.browser",
                    json!({ "tool": "get_page_text", "call_id": "mcp-text", "binding": mcp_binding, "arguments": {} }),
                )
                .await
                .expect("MCP akort.browser")
            })
        };
        let relayed = answer_invoke(
            &mut host,
            "get_page_text",
            json!({ "text": "mcp page text" }),
        )
        .await;
        assert_eq!(relayed["call_id"], "mcp-text");
        let mcp = tokio::time::timeout(std::time::Duration::from_secs(60), mcp)
            .await
            .expect("MCP answers in time")
            .expect("join MCP call");
        assert_eq!(mcp.payload["outcome"], "ok", "{}", mcp.payload);
        assert_eq!(mcp.payload["result"]["text"], "mcp page text");

        let other = host
            .call(json!({ "v": 1, "id": "b2", "type": "bind", "binding": wire_binding("tab-2") }))
            .await;
        let other_id = other["binding"]["binding_id"]
            .as_str()
            .expect("second binding")
            .to_owned();
        host.send(json!({ "v": 1, "id": "u1", "type": "unbind", "binding_id": other_id }))
            .await;
        let (mut unbind, mut stop) = (Value::Null, Value::Null);
        for _ in 0..2 {
            let frame = host.recv().await;
            match frame["type"].as_str() {
                Some("stop") => stop = frame,
                _ => unbind = frame,
            }
        }
        assert_eq!(unbind["outcome"], "ok", "{unbind}");
        assert_eq!(
            stop["binding"]["binding_id"],
            other_id.as_str(),
            "unbind stops the page side: {stop}"
        );
        assert!(rig.revoked(&other_id));

        host.stdin
            .write_all(&((1u32 << 20) + 1).to_le_bytes())
            .await
            .expect("oversized header");
        host.stdin.flush().await.expect("flush");
        let too_large = loop {
            let frame = host.recv().await;
            if frame["type"] != "stop" {
                break frame;
            }
        };
        assert_eq!(too_large["code"], "frame_too_large", "{too_large}");
        let exit = tokio::time::timeout(std::time::Duration::from_secs(60), host.child.wait())
            .await
            .expect("host exits after a fatal frame")
            .expect("wait");
        assert!(exit.success(), "{exit:?}");
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_host_or_executor_calls_are_tool_unavailable() {
        let rig = Rig::without_executor().await;
        let bound = rig
            .bound(None, &binding(ids::AGENT_MAP_VIEW, "default", "tab-1"))
            .await;
        let response = rig
            .invoke(None, v1::BrowserTool::GetPageText, &bound, json!({}))
            .await
            .expect("invoke");
        assert_eq!(error_code(&response), "tool_unavailable");
        assert!(
            rig.state_dir()
                .join(akort_daemon_runtime::browser::BRIDGE_SOCKET_FILE)
                .exists(),
            "the bridge hub listens on the private local socket"
        );
        rig.stop().await;
    }

    /// P1 #3: a foreign caller's origin-changed call is refused before any mutation.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_foreign_caller_cannot_revoke_a_binding_by_changing_its_origin() {
        let rig = Rig::start().await;
        let bound = rig
            .bound(None, &binding(ids::AGENT_MAP_VIEW, "personal", "tab-1"))
            .await;
        let work = rig.mint("work").await;
        let navigated = v1::BrowserTabBinding {
            origin: "https://elsewhere.test".into(),
            ..bound.clone()
        };
        let refused = rig
            .invoke(
                Some(&work),
                v1::BrowserTool::GetPageText,
                &navigated,
                json!({}),
            )
            .await
            .expect_err("foreign profile");
        assert_eq!(refused.code(), Code::PermissionDenied);
        assert!(
            !rig.revoked(&id_of(&bound)),
            "a foreign caller never revokes"
        );

        let agent = rig.agent(ids::AGENT_EVENTS, "lead").await;
        let refused = rig
            .invoke(
                Some(&agent),
                v1::BrowserTool::GetPageText,
                &navigated,
                json!({}),
            )
            .await
            .expect_err("foreign agent");
        assert_eq!(refused.code(), Code::PermissionDenied);
        assert!(!rig.revoked(&id_of(&bound)));

        let mixed = v1::BrowserTabBinding {
            tab_id: "tab-9".into(),
            ..navigated.clone()
        };
        let response = rig
            .invoke(None, v1::BrowserTool::GetPageText, &mixed, json!({}))
            .await
            .expect("invoke");
        assert_eq!(error_code(&response), "identity_mismatch");
        assert!(
            !rig.revoked(&id_of(&bound)),
            "a tuple mismatch is not an origin change"
        );
        rig.stop().await;
    }

    /// P1 #4: direct gRPC enforces the caller role's `akort.browser` access.
    #[tokio::test(flavor = "multi_thread")]
    async fn grpc_enforces_read_only_and_watcher_roles() {
        let rig = Rig::start().await;
        let researcher_id = ids::AGENT_ROUTE_REPLAY;
        let watcher_id = ids::AGENT_OFFLINE_SUITE;
        let own = rig
            .bound(None, &binding(researcher_id, "default", "tab-r"))
            .await;
        let watched = rig
            .bound(None, &binding(watcher_id, "default", "tab-w"))
            .await;
        let researcher = rig.agent(researcher_id, "researcher").await;
        let watcher = rig.agent(watcher_id, "watcher").await;
        let read = rig
            .invoke(
                Some(&researcher),
                v1::BrowserTool::GetPageText,
                &own,
                json!({}),
            )
            .await
            .expect("researcher reads its own tab");
        result_json(&read);
        for (tool, arguments) in [
            (
                v1::BrowserTool::Navigate,
                json!({ "url": "https://app.test/next" }),
            ),
            (v1::BrowserTool::JavascriptTool, json!({ "text": "1" })),
            (
                v1::BrowserTool::FormInput,
                json!({ "ref": "q", "value": "x" }),
            ),
        ] {
            let refused = rig
                .invoke(Some(&researcher), tool, &own, arguments)
                .await
                .expect_err("read-only role");
            assert_eq!(refused.code(), Code::PermissionDenied, "{tool:?}");
        }
        let refused = rig
            .invoke(
                Some(&watcher),
                v1::BrowserTool::GetPageText,
                &watched,
                json!({}),
            )
            .await
            .expect_err("watcher");
        assert_eq!(refused.code(), Code::PermissionDenied);
        rig.stop().await;
    }

    /// P1 #5: `AllowOnce` covers one call of one tool; `AllowScope` stays valid for the binding and origin.
    #[tokio::test(flavor = "multi_thread")]
    async fn allow_once_is_consumed_and_allow_scope_is_reusable() {
        let rig = Rig::start().await;
        let bound = rig
            .bound(None, &binding(ids::AGENT_MAP_VIEW, "default", "tab-1"))
            .await;
        let go = json!({ "url": "https://evil.test/login" });
        let first = approval_ref(
            &rig.invoke(None, v1::BrowserTool::Navigate, &bound, go.clone())
                .await
                .expect("navigate"),
        );
        rig.answer(&first.id, v1::ApprovalDecision::AllowOnce).await;
        let once = rig
            .invoke(None, v1::BrowserTool::Navigate, &bound, go.clone())
            .await
            .expect("navigate");
        assert_eq!(
            result_json(&once)["arguments"]["url"],
            "https://evil.test/login"
        );
        let spent = rig
            .invoke(None, v1::BrowserTool::Navigate, &bound, go.clone())
            .await
            .expect("navigate");
        let renewed = approval_ref(&spent);
        assert_ne!(
            renewed.id, first.id,
            "AllowOnce is consumed by its first call"
        );
        rig.answer(&renewed.id, v1::ApprovalDecision::AllowOnce)
            .await;
        let script = rig
            .invoke(
                None,
                v1::BrowserTool::JavascriptTool,
                &bound,
                json!({ "target_origin": "https://evil.test", "text": "1" }),
            )
            .await
            .expect("javascript_tool");
        let other_tool = approval_ref(&script);
        assert_ne!(
            other_tool.id, first.id,
            "AllowOnce never covers another tool"
        );
        rig.answer(&other_tool.id, v1::ApprovalDecision::Deny).await;
        let again = rig
            .invoke(None, v1::BrowserTool::Navigate, &bound, go.clone())
            .await
            .expect("navigate");
        assert_eq!(
            error_code(&again),
            "approval_denied",
            "Deny is final for the origin"
        );

        let scoped = rig
            .bound(None, &binding(ids::AGENT_MAP_VIEW, "default", "tab-2"))
            .await;
        let request = approval_ref(
            &rig.invoke(None, v1::BrowserTool::Navigate, &scoped, go.clone())
                .await
                .expect("navigate"),
        );
        rig.answer(&request.id, v1::ApprovalDecision::AllowScope)
            .await;
        for (tool, arguments) in [
            (v1::BrowserTool::Navigate, go.clone()),
            (v1::BrowserTool::Navigate, go.clone()),
            (
                v1::BrowserTool::JavascriptTool,
                json!({ "target_origin": "https://evil.test", "text": "1" }),
            ),
        ] {
            let allowed = rig
                .invoke(None, tool, &scoped, arguments)
                .await
                .expect("allowed");
            result_json(&allowed);
        }
        rig.stop().await;
    }

    /// P1 #5: a replacement binding after an origin change pauses its first mutating call behind `NeedsYou`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_changed_origin_replacement_binding_needs_fresh_approval() {
        let rig = Rig::start().await;
        let bridge = rig.mint("default").await;
        let agent = ids::AGENT_MAP_VIEW;
        let bound = rig
            .bound(Some(&bridge), &binding(agent, "default", "tab-1"))
            .await;
        let navigated = v1::BrowserTabBinding {
            origin: "https://elsewhere.test".into(),
            ..bound.clone()
        };
        let changed = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::GetPageText,
                &navigated,
                json!({}),
            )
            .await
            .expect("invoke");
        assert_eq!(error_code(&changed), "identity_mismatch");
        assert!(rig.revoked(&id_of(&bound)));

        let replacement = rig
            .bound(
                Some(&bridge),
                &v1::BrowserTabBinding {
                    r#ref: None,
                    origin: "https://elsewhere.test".into(),
                    document_id: "doc-new".into(),
                    ..binding(agent, "default", "tab-1")
                },
            )
            .await;
        assert_eq!(rig.approval_column(&id_of(&replacement)), "pending");
        let reading = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::GetPageText,
                &replacement,
                json!({}),
            )
            .await
            .expect("read");
        result_json(&reading);
        for (tool, arguments) in [
            (
                v1::BrowserTool::FormInput,
                json!({ "ref": "q", "value": "x" }),
            ),
            (v1::BrowserTool::JavascriptTool, json!({ "text": "1" })),
        ] {
            let paused = rig
                .invoke(Some(&bridge), tool, &replacement, arguments)
                .await
                .expect("gated");
            approval_ref(&paused);
            assert_eq!(
                rig.agent_state(agent),
                Some(v1::AgentState::NeedsYou),
                "{tool:?}"
            );
        }
        let request = approval_ref(
            &rig.invoke(
                Some(&bridge),
                v1::BrowserTool::FormInput,
                &replacement,
                json!({ "ref": "q", "value": "x" }),
            )
            .await
            .expect("form_input"),
        );
        rig.answer(&request.id, v1::ApprovalDecision::AllowScope)
            .await;
        let allowed = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::FormInput,
                &replacement,
                json!({ "ref": "q", "value": "x" }),
            )
            .await
            .expect("form_input");
        result_json(&allowed);
        assert_eq!(rig.approval_column(&id_of(&replacement)), "approved");
        rig.stop().await;
    }

    /// P2: unbinding settles the binding's open approval and wakes the agent it blocked.
    #[tokio::test(flavor = "multi_thread")]
    async fn unbind_settles_open_approvals_and_wakes_the_agent() {
        let rig = Rig::start().await;
        let bridge = rig.mint("default").await;
        let agent = ids::AGENT_MAP_VIEW;
        let bound = rig
            .bound(Some(&bridge), &binding(agent, "default", "tab-1"))
            .await;
        let paused = rig
            .invoke(
                Some(&bridge),
                v1::BrowserTool::Navigate,
                &bound,
                json!({ "url": "https://evil.test/" }),
            )
            .await
            .expect("navigate");
        let request = approval_ref(&paused);
        assert_eq!(rig.agent_state(agent), Some(v1::AgentState::NeedsYou));
        assert_eq!(rig.open_requests(&id_of(&bound)), 1);
        let unbound = rig.unbind(Some(&bridge), &id_of(&bound)).await;
        assert_eq!(phase(&unbound), v1::ReceiptPhase::Completed, "{unbound:?}");
        assert_eq!(rig.open_requests(&id_of(&bound)), 0);
        let settled = rig
            .daemon
            .read(|s| s.get::<v1::OwnerRequest>(&request.id).cloned())
            .expect("request");
        assert_eq!(
            settled
                .resolution
                .and_then(|r| r.answer)
                .and_then(|a| a.answer),
            Some(v1::request_answer::Answer::Approval(
                v1::ApprovalDecision::Deny as i32
            ))
        );
        assert_eq!(rig.agent_state(agent), Some(v1::AgentState::Running));
        rig.stop().await;
    }

    /// P1 #6: conflicting destinations are refused and credential-bearing URLs never echo back.
    #[tokio::test(flavor = "multi_thread")]
    async fn conflicting_destinations_are_refused_without_echoing_secrets() {
        let rig = Rig::start().await;
        let bound = rig
            .bound(None, &binding(ids::AGENT_MAP_VIEW, "default", "tab-1"))
            .await;
        for (tool, arguments) in [
            (
                v1::BrowserTool::Navigate,
                json!({ "url": "https://app.test/", "target_origin": "https://evil.test" }),
            ),
            (
                v1::BrowserTool::Navigate,
                json!({ "url": "https://app.test/", "href": "https://evil.test/x" }),
            ),
            (v1::BrowserTool::Navigate, json!({ "url": "/relative" })),
            (
                v1::BrowserTool::TabsCreate,
                json!({ "origin": "https://evil.test" }),
            ),
            (
                v1::BrowserTool::JavascriptTool,
                json!({ "url": "https://evil.test/" }),
            ),
            (
                v1::BrowserTool::FormInput,
                json!({ "href": "https://evil.test/" }),
            ),
            (
                v1::BrowserTool::Navigate,
                json!({ "url": "https://user:hunter2@evil.test/" }),
            ),
        ] {
            let refused = rig
                .invoke(None, tool, &bound, arguments.clone())
                .await
                .expect_err("conflicting destination");
            assert_eq!(
                refused.code(),
                Code::InvalidArgument,
                "{tool:?} {arguments}"
            );
            assert!(
                !refused.message().contains("hunter2"),
                "{}",
                refused.message()
            );
        }
        let normalized = rig
            .invoke(
                None,
                v1::BrowserTool::Navigate,
                &bound,
                json!({ "url": "HTTPS://APP.test:443/next", "href": "/x" }),
            )
            .await
            .expect("navigate");
        let echoed = result_json(&normalized);
        assert_eq!(
            echoed["arguments"],
            json!({ "url": "https://app.test/next" })
        );
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn oversized_bindings_are_refused_at_admission() {
        let rig = Rig::start().await;
        let oversized = v1::BrowserTabBinding {
            document_id: "d".repeat(akort_daemon_runtime::browser::MAX_TAB_BINDING_ROW_BYTES),
            ..binding(ids::AGENT_MAP_VIEW, "default", "tab-1")
        };
        match rig.bind(None, oversized).await {
            Err(status) => assert_eq!(status.code(), Code::InvalidArgument),
            Ok(receipt) => assert_eq!(issue(&receipt), Some(v1::IssueCode::InvalidArgument)),
        }
        assert_eq!(
            count(&rig.daemon, "SELECT COUNT(*) FROM browser_tab_policies"),
            0
        );
        rig.stop().await;
    }

    impl Rig {
        async fn invoke_unbound(
            &self,
            by: &Bridge,
            tool: v1::BrowserTool,
        ) -> v1::BrowserToolResponse {
            let request = v1::BrowserToolRequest {
                target: Some(local()),
                call_id: rid(),
                tool: Some(tool as i32),
                binding: None,
                arguments_json: "{}".into(),
            };
            self.browser()
                .invoke_browser_tool(self.auth(Some(by), request))
                .await
                .expect("InvokeBrowserTool")
                .into_inner()
        }

        async fn answer_option(
            &self,
            by: Option<&Bridge>,
            request_id: &str,
            option_key: &str,
        ) -> Result<v1::Receipt, tonic::Status> {
            let mut meta = meta(by.map_or(OWNER_DEVICE, |b| b.device.as_str()));
            if let Some(target) = meta.as_mut().and_then(|meta| meta.target.as_mut()) {
                target.mission_id = Some(ids::MISSION_LIVE.into());
            }
            let request = v1::AnswerRequestRequest {
                meta,
                request_id: request_id.into(),
                answer: Some(v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey(option_key.into())),
                }),
            };
            akort_rpc::v1::mission_service_client::MissionServiceClient::new(self.uds.clone())
                .answer_request(self.auth(by, request))
                .await
                .map(tonic::Response::into_inner)
        }

        fn action_prompt(
            &self,
            response: &v1::BrowserToolResponse,
        ) -> (String, v1::ActionPromptBody) {
            let id = approval_ref(response).id;
            let request = self
                .daemon
                .read(|s| s.get::<v1::OwnerRequest>(&id).cloned())
                .expect("stored request");
            match request.body {
                Some(v1::owner_request::Body::ActionPrompt(prompt)) => (id, prompt),
                other => panic!("expected an action prompt, got {other:?}"),
            }
        }

        /// Spawns the real native host for the minted `default` profile and waits for its hub session.
        async fn connect_host(&self, binary: &Path) -> Host {
            self.connect_host_for_profile(binary, "default").await
        }

        async fn connect_host_for_profile(&self, binary: &Path, profile_id: &str) -> Host {
            let mut child = tokio::process::Command::new(binary)
                .arg(format!("--endpoint=unix://{}", self.socket.display()))
                .arg(format!("--state-dir={}", self.state_dir().display()))
                .arg("chrome-extension://akort-test/")
                .env_remove("AKORT_BRIDGE_TOKEN_FILE")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn akort-browser-host");
            let mut host = Host {
                stdin: child.stdin.take().expect("stdin"),
                stdout: child.stdout.take().expect("stdout"),
                child,
            };
            let hello = host
                .call(json!({ "v": 1, "id": "h1", "type": "hello", "extension_version": "0.0.0-test", "browser": "chrome" }))
                .await;
            assert_eq!(hello["daemon_connected"], true, "{hello}");
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                akort_daemon_runtime::browser::bridge_session_connected(&self.daemon, profile_id),
            )
            .await
            .expect("host dials the bridge hub");
            host
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_browser_prompts_run_from_missing_extension_to_denied_tab() {
        let binary = host_binary();
        let rig = Rig::without_executor().await;
        let agent = rig.agent(ids::AGENT_EVENTS, "lead").await;
        let tool = v1::BrowserTool::TabsContext;

        let (first, prompt) = rig.action_prompt(&rig.invoke_unbound(&agent, tool).await);
        assert_eq!(prompt.category, "browser.extension_missing");
        assert_eq!(
            rig.agent_state(ids::AGENT_EVENTS),
            Some(v1::AgentState::NeedsYou)
        );
        let (reused, _) = rig.action_prompt(&rig.invoke_unbound(&agent, tool).await);
        assert_eq!(reused, first, "an open prompt is reused");

        let refused = rig
            .answer_option(Some(&agent), &first, "retry")
            .await
            .expect_err("an agent cannot answer its own prompt");
        assert_eq!(refused.code(), Code::PermissionDenied, "{refused:?}");
        for key in ["setup_extension", "no-such-option"] {
            let receipt = rig
                .answer_option(None, &first, key)
                .await
                .expect("AnswerRequest receipt");
            assert_eq!(
                phase(&receipt),
                v1::ReceiptPhase::Rejected,
                "{key}: {receipt:?}"
            );
            assert_eq!(
                issue(&receipt),
                Some(v1::IssueCode::InvalidArgument),
                "{key}"
            );
        }

        let receipt = rig
            .answer_option(None, &first, "retry")
            .await
            .expect("owner retries");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        let (fresh, prompt) = rig.action_prompt(&rig.invoke_unbound(&agent, tool).await);
        assert_ne!(fresh, first, "still disconnected raises a new prompt");
        assert_eq!(prompt.category, "browser.extension_missing");

        rig.mint("default").await;
        let host = rig.connect_host(&binary).await;
        let receipt = rig
            .answer_option(None, &fresh, "retry")
            .await
            .expect("owner retries after connecting");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        let (no_tab, prompt) = rig.action_prompt(&rig.invoke_unbound(&agent, tool).await);
        assert_eq!(prompt.category, "browser.no_tab_attached");

        let receipt = rig
            .answer_option(None, &no_tab, "deny")
            .await
            .expect("owner denies");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        let denied = rig.invoke_unbound(&agent, tool).await;
        assert_eq!(error_code(&denied), "approval_denied");
        drop(host);
        rig.stop().await;
    }
    /// The popup's own attach -> Retry -> list -> invoke, through the real `akort-browser-host`.
    #[tokio::test(flavor = "multi_thread")]
    async fn popup_attached_tab_serves_the_agent_through_the_native_host() {
        let binary = host_binary();
        let rig = Rig::without_executor().await;
        let agent = rig.agent(ids::AGENT_EVENTS, "lead").await;
        rig.mint("default").await;
        let mut host = rig.connect_host(&binary).await;
        let tool = v1::BrowserTool::GetPageText;
        let (prompt_id, prompt) = rig.action_prompt(&rig.invoke_unbound(&agent, tool).await);
        assert_eq!(prompt.category, "browser.no_tab_attached");

        let bind = host
            .call(json!({ "v": 1, "id": "b1", "type": "bind", "binding": {
                "actor_id": "owner",
                "mission_id": "user-attached",
                "profile_id": "default",
                "tab_id": "12",
                "frame_id": "0",
                "document_id": "doc-12",
                "origin": ORIGIN,
                "attachment": "user_attached"
            } }))
            .await;
        assert_eq!(bind["outcome"], "ok", "{bind}");
        let attached = bind["binding"].clone();
        let binding_id = attached["binding_id"]
            .as_str()
            .expect("binding_id")
            .to_owned();
        assert!(
            rig.list(Some(&agent), None)
                .await
                .expect("list before retry")
                .rows
                .is_empty(),
            "popup tab is invisible before owner Retry"
        );
        let receipt = rig
            .answer_option(None, &prompt_id, "retry")
            .await
            .expect("owner retries");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        assert!(
            rig.list(Some(&agent), None)
                .await
                .expect("list after generic retry")
                .rows
                .is_empty(),
            "generic retry never grants a popup tab implicitly"
        );
        let (picker_id, picker_prompt) = rig.action_prompt(&rig.invoke_unbound(&agent, tool).await);
        assert_eq!(picker_prompt.category, "browser.no_tab_attached");
        assert_eq!(picker_prompt.title, "Choose a browser tab to attach");
        assert_eq!(
            picker_prompt.actions.len(),
            3,
            "{:?}",
            picker_prompt.actions
        );
        let tab_action = &picker_prompt.actions[0];
        assert!(
            tab_action.action_id.starts_with("tab-"),
            "expected explicit tab action, got {tab_action:?}"
        );
        assert_eq!(
            tab_action.style,
            Some(v1::PromptActionStyle::Secondary as i32)
        );
        let receipt = rig
            .answer_option(None, &picker_id, &tab_action.action_id)
            .await
            .expect("owner selects popup tab");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        let retried = rig.invoke_unbound(&agent, tool).await;
        assert_eq!(error_code(&retried), "binding_required");

        let listed = rig.list(Some(&agent), None).await.expect("list").rows;
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(id_of(&listed[0]), binding_id);
        assert_eq!(listed[0].actor_id, "owner");
        assert_eq!(listed[0].mission_id, "user-attached");
        assert_eq!(
            listed[0].attachment,
            Some(v1::BrowserTabAttachment::UserAttached as i32)
        );

        let other = rig.agent(ids::AGENT_MAP_VIEW, "lead").await;
        assert!(
            rig.list(Some(&other), None)
                .await
                .expect("other list")
                .rows
                .is_empty(),
            "another agent cannot see a popup tab granted to the first agent"
        );
        let other_denied = rig
            .invoke(Some(&other), tool, &listed[0], json!({}))
            .await
            .expect_err("another agent cannot invoke the popup tab");
        assert_eq!(
            other_denied.code(),
            Code::PermissionDenied,
            "{other_denied:?}"
        );

        let refused = rig
            .try_unbind(Some(&agent), &binding_id)
            .await
            .expect_err("an agent cannot unbind the owner's tab");
        assert_eq!(refused.code(), Code::PermissionDenied, "{refused:?}");
        assert!(!rig.revoked(&binding_id));

        let (response, relayed) = tokio::join!(
            rig.invoke(Some(&agent), tool, &listed[0], json!({})),
            answer_invoke(&mut host, "get_page_text", json!({ "text": "popup page" })),
        );
        for key in [
            "binding_id",
            "actor_id",
            "mission_id",
            "profile_id",
            "tab_id",
            "frame_id",
            "document_id",
            "origin",
            "attachment",
        ] {
            assert_eq!(
                relayed["binding"][key], attached[key],
                "the extension only accepts its stored {key}"
            );
        }
        let response = response.expect("agent invoke");
        assert_eq!(result_json(&response)["text"], "popup page");
        drop(host);
        rig.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unbound_call_with_only_disconnected_profile_binding_prompts_no_tab_attached() {
        let binary = host_binary();
        let rig = Rig::without_executor().await;
        let agent = rig.agent(ids::AGENT_EVENTS, "lead").await;
        let _offline = rig
            .bound(None, &binding(ids::AGENT_EVENTS, "offline-prof", "tab-off"))
            .await;

        let (missing_id, missing_prompt) = rig.action_prompt(
            &rig.invoke_unbound(&agent, v1::BrowserTool::GetPageText)
                .await,
        );
        assert_eq!(missing_prompt.category, "browser.extension_missing");
        let retried = rig
            .answer_option(None, &missing_id, "retry")
            .await
            .expect("retry extension missing");
        assert_eq!(phase(&retried), v1::ReceiptPhase::Completed, "{retried:?}");

        rig.mint("online-prof").await;
        let host = rig.connect_host_for_profile(&binary, "online-prof").await;
        let (_, no_tab_prompt) = rig.action_prompt(
            &rig.invoke_unbound(&agent, v1::BrowserTool::GetPageText)
                .await,
        );
        assert_eq!(no_tab_prompt.category, "browser.no_tab_attached");
        drop(host);
        rig.stop().await;
    }
}
