use super::*;

#[test]
fn matrix_classifier_rejects_stub_answers() {
    let stub_receipt = Ok(Some(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        issue: Some(v1::Issue {
            code: Some(v1::IssueCode::Unsupported as i32),
            ..Default::default()
        }),
        ..Default::default()
    }));
    let unimplemented = Err(tonic::Status::unimplemented("stub"));
    let served = Ok(None);
    for stub in [&stub_receipt, &unimplemented] {
        assert_eq!(matrix_violations("S/Live", stub).len(), 1, "{stub:?}");
    }
    assert!(matrix_violations("S/Live", &served).is_empty());
}

pub(super) fn assert_code<T: std::fmt::Debug>(
    result: Result<T, tonic::Status>,
    code: Code,
    what: &str,
) {
    let status = result.expect_err(what);
    assert_eq!(status.code(), code, "{what}: {status:?}");
    assert!(!status.message().contains(NOT_SERVED), "{what}: {status:?}");
}

async fn grant_thread(live: &Live, grantee: &str, thread: &str) -> String {
    let receipt = live
        .missions(&live.owner())
        .create_thread_read_grant(v1::CreateThreadReadGrantRequest {
            meta: meta(local(), 0),
            thread_id: thread.into(),
            grantee_id: grantee.into(),
            grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        })
        .await
        .expect("create grant")
        .into_inner();
    assert_accepted(&receipt);
    receipt.result.expect("grant ref").id
}

#[tokio::test]
async fn thread_read_grants_are_scoped_to_the_granted_agent() {
    let dir = TestDir::new("rpc-matrix-grants");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let grant_id = grant_thread(&live, SR_ROOT, ids::THREAD_MAP_VIEW).await;
    let granted = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let ungranted = Agent::mint(&live.daemon, AI_ROOT, "coordinator").await;

    let mut reader = live.missions(&granted.caller);
    for (thread, entity) in [
        (Some(ids::THREAD_MAP_VIEW), None),
        (None, Some(ids::THREAD_MAP_VIEW)),
    ] {
        let rows = reader
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
                window: thread_window(thread, entity),
            })
            .await
            .expect("the grantee lists its foreign-mission grant")
            .into_inner()
            .rows;
        let ids: Vec<_> = rows
            .iter()
            .map(|row| row.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default())
            .collect();
        assert_eq!(ids, vec![grant_id.clone()], "{thread:?}/{entity:?}");
        assert_eq!(rows[0].thread_id, ids::THREAD_MAP_VIEW);
        assert_eq!(rows[0].grantee_id, SR_ROOT);
    }

    let mut outsider = live.missions(&ungranted.caller);
    for window in [thread_window(Some(ids::THREAD_MAP_VIEW), None), win()] {
        let rows = outsider
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest { window })
            .await
            .expect("an ungranted agent reads its own (empty) grants")
            .into_inner()
            .rows;
        assert!(rows.is_empty(), "foreign grants leaked: {rows:?}");
    }

    assert_code(
        reader
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
                window: thread_window(Some(ids::THREAD_MAP_VIEW), Some(ids::THREAD_COORDINATOR)),
            })
            .await,
        Code::InvalidArgument,
        "disagreeing thread_id/entity_id",
    );
    live.shutdown().await;
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[tokio::test]
async fn fetch_artifact_streams_from_the_configured_manifest_root_to_mission_agents_only() {
    let dir = TestDir::new("rpc-matrix-artifact");
    let manifest_root = TestDir::new("rpc-matrix-manifests");
    let manifest = b"{\"attempt_id\":\"att-matrix\"}\n{\"passed\":true}\n".to_vec();
    let digest = sha256_hex(&manifest);
    std::fs::create_dir_all(manifest_root.path().join("sha256")).expect("sha256 dir");
    std::fs::write(manifest_root.path().join("sha256").join(&digest), &manifest)
        .expect("write manifest");
    let mut config = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_account_providers(akort_daemon_harness::test_support::account_port())
        .with_atlas_seed();
    config.verify = VerifyConfig {
        manifest_root: Some(manifest_root.path().to_path_buf()),
        ..Default::default()
    };
    let daemon = AkortDaemon::open(config).expect("open daemon");
    assert!(
        !dir.path()
            .join("verify/manifests/sha256")
            .join(&digest)
            .exists(),
        "the bytes exist only under the custom manifest root"
    );
    let (sha, len) = (digest.clone(), manifest.len() as u64);
    daemon
        .host(move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "att-matrix", 1)),
                source_revision: "cafebabe".into(),
                digest: format!("sha256:{sha}"),
                media_type: MANIFEST_MEDIA_TYPE.into(),
                size_bytes: len,
                author_id: ids::AGENT_EVENTS.into(),
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("artifact");
    let live = Live::start(daemon).await;
    let request = v1::FetchArtifactRequest {
        target: Some(local()),
        artifact_id: "att-matrix".into(),
        expected_sha256: String::new(),
        offset: 0,
    };

    let same_mission = Agent::mint(&live.daemon, ids::AGENT_CLIENT, "lead").await;
    let mut stream =
        ArtifactServiceClient::with_interceptor(live.channel.clone(), same_mission.caller.clone())
            .fetch_artifact(request.clone())
            .await
            .expect("a same-mission agent opens the stream")
            .into_inner();
    let mut chunks = Vec::new();
    while let Some(chunk) = tokio::time::timeout(CALL_DEADLINE, stream.next())
        .await
        .expect("chunk within deadline")
    {
        chunks.push(chunk.expect("chunk"));
    }
    let streamed: Vec<u8> = chunks.iter().flat_map(|c| c.data.clone()).collect();
    assert_eq!(streamed, manifest);
    assert!(chunks.iter().all(|c| c.sha256 == digest));

    let transport =
        GrpcTransport::connect_with_auth(&live.endpoint, Some(same_mission.caller.grpc_auth()))
            .await
            .expect("akort-client transport");
    let verified = transport
        .fetch_artifact_bytes(request.clone(), 1 << 20)
        .await
        .expect("akort-client verifies the streamed digest");
    assert_eq!(verified, manifest);

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let denied =
        ArtifactServiceClient::with_interceptor(live.channel.clone(), foreign.caller.clone())
            .fetch_artifact(request)
            .await;
    let denied = match denied {
        Ok(response) => response
            .into_inner()
            .next()
            .await
            .expect("an item")
            .map(|_| ()),
        Err(status) => Err(status),
    };
    assert_code(
        denied,
        Code::PermissionDenied,
        "cross-mission FetchArtifact",
    );
    live.shutdown().await;
}

#[tokio::test]
async fn browser_reads_and_tools_deny_cross_mission_agents() {
    let dir = TestDir::new("rpc-matrix-browser-scope");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let live_mission = || v1::Target {
        mission_id: Some(ids::MISSION_LIVE.into()),
        ..local()
    };
    let bindings = || v1::ListTabBindingsRequest {
        window: Some(v1::Window {
            target: Some(live_mission()),
            ..win().expect("window")
        }),
    };
    let tool = || v1::BrowserToolRequest {
        target: Some(live_mission()),
        call_id: "rpc-matrix-tool".into(),
        ..Default::default()
    };

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    live.browser(&coordinator.caller)
        .list_tab_bindings(bindings())
        .await
        .expect("a same-mission agent lists its mission's tab bindings");
    assert_code(
        live.browser(&coordinator.caller)
            .invoke_browser_tool(tool())
            .await,
        Code::InvalidArgument,
        "a same-mission agent reaches the InvokeBrowserTool handler",
    );

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    assert_code(
        live.browser(&foreign.caller)
            .list_tab_bindings(bindings())
            .await,
        Code::PermissionDenied,
        "cross-mission ListTabBindings",
    );
    assert_code(
        live.browser(&foreign.caller)
            .invoke_browser_tool(tool())
            .await,
        Code::PermissionDenied,
        "cross-mission InvokeBrowserTool",
    );
    live.shutdown().await;
}

fn gate_target(node: Option<&str>, entity: Option<&str>) -> v1::Target {
    v1::Target {
        node_id: node.map(str::to_owned),
        entity_id: entity.map(str::to_owned),
        ..local()
    }
}

#[tokio::test]
async fn design_gate_reads_follow_mission_scope() {
    let dir = TestDir::new("rpc-matrix-design");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let target = gate_target(Some(ids::NODE_MAP_VIEW), Some(ids::NODE_MAP_VIEW));
    let owner_gate = live
        .plan(&live.owner())
        .get_design_gate(target.clone())
        .await
        .expect("owner reads the gate")
        .into_inner();
    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let agent_gate = live
        .plan(&coordinator.caller)
        .get_design_gate(target.clone())
        .await
        .expect("a same-mission agent reads the gate")
        .into_inner();
    assert_eq!(agent_gate, owner_gate);

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    assert_code(
        live.plan(&foreign.caller).get_design_gate(target).await,
        Code::PermissionDenied,
        "cross-mission GetDesignGate",
    );
    let mut plan = live.plan(&live.owner());
    assert_code(
        plan.get_design_gate(gate_target(
            Some(ids::NODE_MAP_VIEW),
            Some(ids::NODE_LOCATION_STREAM),
        ))
        .await,
        Code::InvalidArgument,
        "disagreeing node_id/entity_id",
    );
    assert_code(
        plan.get_design_gate(gate_target(Some(ids::NODE_MAP_VIEW), None))
            .await,
        Code::InvalidArgument,
        "missing entity_id",
    );
    live.shutdown().await;
}

/// Counts every open, read or listing of `folder` and its files since the last call.
#[cfg(target_os = "linux")]
pub(super) struct ReadWatch(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl ReadWatch {
    pub(super) fn on(folder: &std::path::Path) -> Self {
        use rustix::fs::inotify::{CreateFlags, WatchFlags, add_watch, init};

        let watch = init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).expect("inotify");
        add_watch(&watch, folder, WatchFlags::OPEN | WatchFlags::ACCESS).expect("watch");
        Self(watch)
    }

    pub(super) fn reads(&self) -> usize {
        let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
        let mut events = rustix::fs::inotify::Reader::new(&self.0, &mut buffer);
        let mut seen = 0;
        loop {
            match events.next() {
                Ok(_) => seen += 1,
                Err(rustix::io::Errno::AGAIN) => return seen,
                Err(error) => panic!("inotify: {error}"),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_login_scan_reads_no_file_for_a_device_or_an_agent() {
    let (dir, user) = (
        TestDir::new("rpc-matrix-scan"),
        TestDir::new("rpc-matrix-scan-home"),
    );
    let planted = user.path().join(".claude");
    std::fs::create_dir(&planted).expect("planted folder");
    std::fs::write(
        planted.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-planted"}}"#,
    )
    .expect("planted login");
    let config = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_account_providers(akort_daemon_harness::test_support::account_port())
        .with_user_home(Some(user.path().to_path_buf()))
        .with_atlas_seed();
    let live = Live::start(AkortDaemon::open(config).expect("open daemon")).await;
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let scan = || v1::ListAccountSourcesRequest {
        window: win(),
        scan_local_logins: true,
    };

    live.plan(&agent.caller)
        .get_design_gate(gate_target(
            Some(ids::NODE_MAP_VIEW),
            Some(ids::NODE_MAP_VIEW),
        ))
        .await
        .expect("the agent's token is valid");
    let watch = ReadWatch::on(&planted);
    for (who, caller) in [("device", Caller::phone()), ("agent", agent.caller.clone())] {
        assert_code(
            live.routing(&caller).list_account_sources(scan()).await,
            Code::PermissionDenied,
            &format!("{who} login scan"),
        );
        assert_eq!(watch.reads(), 0, "{who}: refused before any read");
    }

    let listed = live
        .routing(&live.owner())
        .list_account_sources(scan())
        .await
        .expect("owner scans")
        .into_inner();
    let logins = listed.local_logins.expect("the scan ran").logins;
    assert_eq!(logins.len(), 1, "{logins:?}");
    assert_eq!(logins[0].provider_key, "claude");
    assert!(logins[0].source_path.ends_with("/.claude"), "{logins:?}");
    assert!(watch.reads() > 0, "the watch sees the scan of the owner");
    live.shutdown().await;
}

#[tokio::test]
async fn host_admin_and_owner_only_reads_deny_the_wrong_callers() {
    let dir = TestDir::new("rpc-matrix-host-admin");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let policy = || v1::GetModelApprovalPolicyRequest {
        target: Some(local()),
        role_key: ids::ROLE_PROBE.into(),
        model_key: ids::MODEL_CLAUDE_OPUS.into(),
    };
    for (who, caller) in [("owner", live.owner()), ("device", Caller::phone())] {
        let read = live
            .routing(&caller)
            .get_model_approval_policy(policy())
            .await
            .unwrap_or_else(|status| panic!("{who} reads the approval policy: {status:?}"))
            .into_inner();
        assert_eq!(read.role_key, ids::ROLE_PROBE);
    }
    assert_code(
        live.routing(&agent.caller)
            .get_model_approval_policy(policy())
            .await,
        Code::PermissionDenied,
        "agent GetModelApprovalPolicy",
    );

    let sources = || v1::ListAccountSourcesRequest {
        window: win(),
        ..Default::default()
    };
    live.routing(&live.owner())
        .list_account_sources(sources())
        .await
        .expect("owner lists account sources");
    let foreign = || Some(target("env-foreign"));
    assert_code(
        live.routing(&live.owner())
            .get_model_approval_policy(v1::GetModelApprovalPolicyRequest {
                target: foreign(),
                ..policy()
            })
            .await,
        Code::NotFound,
        "foreign-environment GetModelApprovalPolicy",
    );
    let mut foreign_window = win();
    if let Some(window) = foreign_window.as_mut() {
        window.target = foreign();
    }
    assert_code(
        live.routing(&live.owner())
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: foreign_window,
                ..Default::default()
            })
            .await,
        Code::NotFound,
        "foreign-environment ListAccountSources",
    );
    for (who, caller) in [("device", Caller::phone()), ("agent", agent.caller.clone())] {
        assert_code(
            live.routing(&caller).list_account_sources(sources()).await,
            Code::PermissionDenied,
            &format!("{who} ListAccountSources"),
        );
    }

    let items = || v1::ListImportItemsRequest {
        window: win(),
        manifest_ref: Some(v1::Ref {
            kind: "imports".into(),
            id: "import-absent".into(),
            ..Default::default()
        }),
    };
    for (who, caller) in [("owner", live.owner()), ("device", Caller::phone())] {
        let mut missions = live.missions(&caller);
        let first = missions
            .list_imports(v1::ListImportsRequest { window: win() })
            .await
            .unwrap_or_else(|status| panic!("{who} ListImports: {status:?}"))
            .into_inner();
        let second = missions
            .list_imports(v1::ListImportsRequest { window: win() })
            .await
            .expect("repeat ListImports")
            .into_inner();
        let at = first.at.clone().expect("ListImports carries its cut");
        assert_eq!(at.environment_id, ids::ENV_LOCAL);
        assert_eq!(
            second.at, first.at,
            "{who}: an idle ledger reads at one cut"
        );
        let listed = missions
            .list_import_items(items())
            .await
            .unwrap_or_else(|status| panic!("{who} ListImportItems: {status:?}"))
            .into_inner();
        assert_eq!(listed.at, first.at, "{who}: items read at the same cut");
    }
    let mut agent_missions = live.missions(&agent.caller);
    assert_code(
        agent_missions
            .list_imports(v1::ListImportsRequest { window: win() })
            .await,
        Code::PermissionDenied,
        "agent ListImports",
    );
    assert_code(
        agent_missions.list_import_items(items()).await,
        Code::PermissionDenied,
        "agent ListImportItems",
    );
    live.shutdown().await;
}

fn bounded(thread: Option<&str>, entity: Option<&str>) -> v1::ListTranscriptRequest {
    v1::ListTranscriptRequest {
        window: thread_window(thread, entity),
        bounds: Some(v1::TranscriptReadBounds {
            max_items: Some(1),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn bounded_transcript_reads_follow_mission_scope_and_grants() {
    let dir = TestDir::new("rpc-matrix-transcript");
    let live = Live::start(open_seeded(&dir, clock())).await;
    grant_thread(&live, SR_ROOT, ids::THREAD_MAP_VIEW).await;
    let same_mission = Agent::mint(&live.daemon, ids::AGENT_CLIENT, "lead").await;
    let granted = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let ungranted = Agent::mint(&live.daemon, AI_ROOT, "coordinator").await;

    let cases = [
        (
            "owner",
            live.owner(),
            bounded(Some(ids::THREAD_MAP_VIEW), None),
        ),
        (
            "same-mission agent",
            same_mission.caller.clone(),
            bounded(None, Some(ids::AGENT_MAP_VIEW)),
        ),
        (
            "granted cross-mission agent",
            granted.caller.clone(),
            bounded(Some(ids::THREAD_MAP_VIEW), None),
        ),
    ];
    let mut pages = Vec::new();
    for (who, caller, request) in cases {
        let page = live
            .missions(&caller)
            .list_transcript(request)
            .await
            .unwrap_or_else(|status| panic!("{who} bounded ListTranscript: {status:?}"))
            .into_inner();
        assert_eq!(page.rows.len(), 1, "{who}");
        assert!(
            page.rows
                .iter()
                .all(|r| r.thread_id == ids::THREAD_MAP_VIEW)
        );
        assert!(
            page.next_after_ordinal.is_some(),
            "{who} resumes by ordinal"
        );
        assert!(page.page.is_none() && page.at.is_some(), "{who}");
        pages.push(page.rows);
    }
    assert!(
        pages.windows(2).all(|w| w[0] == w[1]),
        "every caller reads the same first row"
    );

    assert_code(
        live.missions(&ungranted.caller)
            .list_transcript(bounded(Some(ids::THREAD_MAP_VIEW), None))
            .await,
        Code::PermissionDenied,
        "ungranted cross-mission bounded ListTranscript",
    );
    let mut owner = live.missions(&live.owner());
    assert_code(
        owner
            .list_transcript(bounded(
                Some(ids::THREAD_MAP_VIEW),
                Some(ids::AGENT_MAP_VIEW),
            ))
            .await,
        Code::InvalidArgument,
        "both thread_id and entity_id",
    );
    assert_code(
        owner.list_transcript(bounded(None, None)).await,
        Code::InvalidArgument,
        "neither thread_id nor entity_id",
    );
    live.shutdown().await;
}

#[tokio::test]
async fn adopt_agent_admits_the_coordinator_and_denies_a_foreign_agent() {
    let dir = TestDir::new("rpc-matrix-adopt");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let request = |agent: &Agent| v1::AdoptAgentRequest {
        meta: agent.meta(node(ids::NODE_MAP_VIEW)),
        agent_id: ids::AGENT_MAP_VIEW.into(),
    };
    let receipt = live
        .plan(&coordinator.caller)
        .adopt_agent(request(&coordinator))
        .await
        .expect("the coordinator passes the PlanEdit guard")
        .into_inner();
    assert_ne!(
        issue(&receipt),
        Some(v1::IssueCode::PermissionDenied),
        "{receipt:?}"
    );

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    match live
        .plan(&foreign.caller)
        .adopt_agent(request(&foreign))
        .await
    {
        Err(status) => assert_eq!(status.code(), Code::PermissionDenied, "{status:?}"),
        Ok(receipt) => assert_rejected(&receipt.into_inner(), v1::IssueCode::PermissionDenied),
    }
    live.shutdown().await;
}

#[tokio::test]
async fn update_and_bridge_rpcs_are_owner_only() {
    let dir = TestDir::new("rpc-matrix-owner-only");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let callers = [
        (
            "device",
            Caller::phone(),
            meta(local(), 0).map(|mut m| {
                m.device_id = ids::DEVICE_PHONE.into();
                m
            }),
        ),
        ("agent", agent.caller.clone(), agent.meta(local())),
    ];
    for (who, caller, meta) in callers {
        let mut update = live.update(&caller);
        let mut browser = live.browser(&caller);
        let mut outcomes: Vec<(&str, Outcome)> = Vec::new();
        outcomes.push((
            "GetUpdateStatus",
            observe(
                "GetUpdateStatus",
                update.get_update_status(v1::GetUpdateStatusRequest::default()),
            )
            .await,
        ));
        outcomes.push((
            "CheckForUpdate",
            observe(
                "CheckForUpdate",
                update.check_for_update(v1::CheckForUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "StageUpdate",
            observe(
                "StageUpdate",
                update.stage_update(v1::StageUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "ApplyUpdate",
            observe(
                "ApplyUpdate",
                update.apply_update(v1::ApplyUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "CancelUpdate",
            observe(
                "CancelUpdate",
                update.cancel_update(v1::CancelUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "SetUpdatePolicy",
            observe(
                "SetUpdatePolicy",
                update.set_update_policy(v1::SetUpdatePolicyRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "MintBridgeToken",
            observe(
                "MintBridgeToken",
                browser.mint_bridge_token(v1::MintBridgeTokenRequest::default()),
            )
            .await,
        ));
        outcomes.push((
            "RevokeBridgeToken",
            observe(
                "RevokeBridgeToken",
                browser.revoke_bridge_token(v1::RevokeBridgeTokenRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        let channel = live.channel.clone();
        let mut environment = EnvironmentServiceClient::with_interceptor(channel, caller.clone());
        outcomes.push((
            "ContinueAccountLogin",
            observe(
                "ContinueAccountLogin",
                environment.continue_account_login(continue_login(Some("4/code"))),
            )
            .await,
        ));
        assert_eq!(outcomes.len(), 9);
        for (rpc, outcome) in outcomes {
            let status = outcome.expect_err(&format!("{who} {rpc} must be refused"));
            assert_eq!(
                status.code(),
                Code::PermissionDenied,
                "{who} {rpc}: {status:?}"
            );
            assert!(
                !status.message().contains(NOT_SERVED),
                "{who} {rpc}: {status:?}"
            );
        }
    }
    live.shutdown().await;
}

#[tokio::test]
async fn get_resource_usage_is_host_admin_only() {
    let dir = TestDir::new("rpc-matrix-resource-usage");
    let live = Live::start(open_seeded(&dir, clock())).await;
    for (who, caller) in [("owner", live.owner()), ("device", Caller::phone())] {
        let mut environment =
            EnvironmentServiceClient::with_interceptor(live.channel.clone(), caller);
        let usage = environment
            .get_resource_usage(v1::GetResourceUsageRequest::default())
            .await
            .unwrap_or_else(|status| panic!("{who} must read GetResourceUsage: {status:?}"))
            .into_inner();
        assert!(
            usage.unavailable_reason.is_some(),
            "{who} sees unavailable_reason when resources are not configured: {usage:?}"
        );
    }
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut environment =
        EnvironmentServiceClient::with_interceptor(live.channel.clone(), agent.caller);
    assert_code(
        environment
            .get_resource_usage(v1::GetResourceUsageRequest::default())
            .await,
        Code::PermissionDenied,
        "agent GetResourceUsage",
    );
    live.shutdown().await;
}
