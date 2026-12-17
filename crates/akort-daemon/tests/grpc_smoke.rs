mod common;

use std::time::Duration;

use akort_daemon::fixture::ids;
use akort_daemon::v1;
use akort_daemon::v1::artifact_service_client::ArtifactServiceClient;
use akort_daemon::v1::browser_service_client::BrowserServiceClient;
use akort_daemon::v1::client_frame::Frame as Out;
use akort_daemon::v1::environment_service_client::EnvironmentServiceClient;
use akort_daemon::v1::event_stream_service_client::EventStreamServiceClient;
use akort_daemon::v1::mission_service_client::MissionServiceClient;
use akort_daemon::v1::plan_service_client::PlanServiceClient;
use akort_daemon::v1::pr_service_client::PrServiceClient;
use akort_daemon::v1::routing_service_client::RoutingServiceClient;
use akort_daemon::v1::search_service_client::SearchServiceClient;
use akort_daemon::v1::server_frame::Frame as In;
use akort_daemon::v1::tree_service_client::TreeServiceClient;
use common::*;
use tokio_stream::StreamExt;

fn window(page_size: u32, token: &str) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(local()),
        page: Some(v1::PageRequest {
            page_size,
            page_token: token.into(),
        }),
        ..Default::default()
    })
}

async fn next(inbound: &mut tonic::Streaming<v1::ServerFrame>) -> In {
    tokio::time::timeout(Duration::from_secs(10), inbound.next())
        .await
        .expect("frame within deadline")
        .expect("stream open")
        .expect("frame ok")
        .frame
        .expect("frame body")
}

fn queue(message: &str) -> v1::QueueRequest {
    v1::QueueRequest {
        meta: meta(entity(ids::AGENT_COORDINATOR), 0),
        message_ref: Some(v1::Ref {
            kind: "messages".into(),
            id: message.into(),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn loopback_tonic_serves_unary_and_bidirectional_sync() {
    let dir = TestDir::new("grpc");
    let daemon = open_seeded(&dir, clock());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");

    let auth = owner_auth(&daemon);
    let mut tree = TreeServiceClient::with_interceptor(channel.clone(), auth.clone());
    let subtree = tree
        .list_subtree(v1::ListSubtreeRequest {
            window: window(50, ""),
            root_id: ids::AGENT_COORDINATOR.into(),
            min_depth: 0,
            max_depth: 1,
        })
        .await
        .expect("subtree")
        .into_inner();
    assert_eq!(subtree.rows.len(), 8, "Coordinator plus seven direct leads");
    assert_eq!(
        subtree.page.as_ref().and_then(|p| p.total_count_hint),
        Some(8)
    );
    let full = tree
        .list_subtree(v1::ListSubtreeRequest {
            window: window(500, ""),
            root_id: ids::AGENT_COORDINATOR.into(),
            min_depth: 0,
            max_depth: 0,
        })
        .await
        .expect("full tree")
        .into_inner();
    assert_eq!(full.rows.len(), 126);

    // Many small pages with opaque tokens; a token from another query is rejected.
    let mut routing = RoutingServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut token = String::new();
    let mut harnesses = Vec::new();
    loop {
        let page = routing
            .list_harnesses(v1::ListHarnessesRequest {
                window: window(5, &token),
            })
            .await
            .expect("harness page")
            .into_inner();
        assert!(page.rows.len() <= 5);
        harnesses.extend(page.rows.into_iter().map(|h| h.harness_key));
        let info = page.page.expect("page info");
        if !info.has_more {
            break;
        }
        token = info.next_page_token;
    }
    assert_eq!(harnesses.len(), 17);
    let wrong = MissionServiceClient::with_interceptor(channel.clone(), auth.clone())
        .list_missions(v1::ListMissionsRequest {
            window: window(5, &token_for_harness(&mut routing).await),
        })
        .await;
    assert_eq!(
        wrong.expect_err("foreign token").code(),
        tonic::Code::InvalidArgument
    );

    let capabilities = routing
        .list_capabilities(v1::ListCapabilitiesRequest {
            window: window(50, ""),
            harness_key: ids::HARNESS_LOCAL_V1.into(),
            model_key: Some(ids::MODEL_QWEN.into()),
            account_key: None,
            host_environment_id: None,
        })
        .await
        .expect("capabilities")
        .into_inner();
    assert_eq!(capabilities.rows.len(), 9);
    let low_mem = capabilities
        .rows
        .iter()
        .find(|c| c.key == "low_memory")
        .expect("low_memory capability");
    assert_eq!(
        low_mem.support,
        Some(v1::CapabilitySupport::Supported as i32)
    );
    assert_eq!(
        low_mem.reason,
        "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess)."
    );
    for (harness_key, expected_support, expected_reason) in [
        (
            ids::HARNESS_CLAUDE,
            v1::CapabilitySupport::Unavailable,
            "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process.",
        ),
        (
            ids::HARNESS_CODEX,
            v1::CapabilitySupport::Supported,
            "Single shared codex app-server multiplexes concurrent threads in one process.",
        ),
        (
            ids::HARNESS_OPENCODE,
            v1::CapabilitySupport::Supported,
            "Single shared opencode serve daemon serves unlimited concurrent sessions.",
        ),
        (
            ids::HARNESS_ANTIGRAVITY,
            v1::CapabilitySupport::Supported,
            "Single shared ACP server per account multiplexes concurrent sessions.",
        ),
        (
            "lab-runner",
            v1::CapabilitySupport::Partial,
            "Depends on whether the custom ACP binary multiplexes sessions.",
        ),
    ] {
        let caps = routing
            .list_capabilities(v1::ListCapabilitiesRequest {
                window: window(50, ""),
                harness_key: harness_key.into(),
                model_key: None,
                account_key: None,
                host_environment_id: None,
            })
            .await
            .expect("harness capabilities")
            .into_inner();
        assert_eq!(caps.rows.len(), 9);
        let row = caps
            .rows
            .iter()
            .find(|c| c.key == "low_memory")
            .expect("low_memory row");
        assert_eq!(row.support, Some(expected_support as i32), "{harness_key}");
        assert_eq!(row.reason, expected_reason, "{harness_key}");
    }
    let pins = routing
        .list_pins(v1::ListPinsRequest {
            window: window(100, ""),
            account_key: Some(ids::ACCOUNT_NORTH.into()),
            agent_id: None,
        })
        .await
        .expect("pins")
        .into_inner();
    assert_eq!(pins.rows.len(), 8);

    let missions = MissionServiceClient::with_interceptor(channel.clone(), auth.clone())
        .list_missions(v1::ListMissionsRequest {
            window: window(50, ""),
        })
        .await
        .expect("missions")
        .into_inner();
    assert_eq!(missions.rows.len(), 4);
    let live = missions
        .rows
        .iter()
        .find(|m| m.r#ref.as_ref().is_some_and(|r| r.id == ids::MISSION_LIVE))
        .expect("live courier");
    assert_eq!(
        live.counts.as_ref().map(|c| (c.running, c.waiting)),
        Some((18, 6))
    );
    assert_eq!(live.request_count, 2);

    let hits = SearchServiceClient::with_interceptor(channel.clone(), auth.clone())
        .search(v1::SearchRequest {
            window: window(10, ""),
            query: "map view".into(),
            kinds: vec![],
            context: None,
        })
        .await
        .expect("search")
        .into_inner();
    assert_eq!(
        hits.rows.first().map(|h| h.label.as_str()),
        Some("Map view")
    );

    let gate = PlanServiceClient::with_interceptor(channel.clone(), auth.clone())
        .get_lane_gate(node(ids::NODE_MAP_VIEW))
        .await
        .expect("gate")
        .into_inner();
    assert!(!gate.eligible);
    assert_eq!(gate.head_sha, ids::HEAD_248);
    let blockers = MissionServiceClient::with_interceptor(channel.clone(), auth.clone())
        .list_blockers(v1::ListBlockersRequest {
            window: window(10, ""),
            blockers: gate.blockers_ref.clone(),
        })
        .await
        .expect("blockers")
        .into_inner();
    assert_eq!(blockers.rows.len() as u64, gate.blocker_count);
    let prs = PrServiceClient::with_interceptor(channel.clone(), auth.clone())
        .list_prs(v1::ListPrsRequest {
            window: window(10, ""),
        })
        .await
        .expect("prs")
        .into_inner();
    assert_eq!(prs.rows.len(), 4);
    let environments = EnvironmentServiceClient::with_interceptor(channel.clone(), auth.clone())
        .list_environments(v1::ListEnvironmentsRequest {
            window: window(10, ""),
        })
        .await
        .expect("environments")
        .into_inner();
    assert_eq!(environments.rows.len(), 5);

    // Bidirectional SyncEvents with two independent interests.
    let (outbound, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(16);
    let response = EventStreamServiceClient::with_interceptor(channel.clone(), auth.clone())
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("sync");
    assert_eq!(
        response
            .metadata()
            .get("x-akort-stream-epoch")
            .and_then(|v| v.to_str().ok()),
        Some(daemon.stream_epoch())
    );
    let mut inbound = response.into_inner();
    let subscribe =
        |interest: &str, generation: u64, collection: &str, after: Option<u64>| v1::ClientFrame {
            frame: Some(Out::Subscribe(v1::SubscribeRequest {
                interest_id: interest.into(),
                generation,
                target: Some(local()),
                collection: collection.into(),
                filter: String::new(),
                after_cursor: after,
                stream_epoch: Some(daemon.stream_epoch().into()),
                read_proof: None,
                gateway_read_proof: None,
            })),
        };
    outbound
        .send(subscribe("queue", 1, "queue", None))
        .await
        .expect("subscribe");
    let snapshot = match next(&mut inbound).await {
        In::Ready(ready) => {
            assert_eq!((ready.interest_id.as_str(), ready.generation), ("queue", 1));
            ready.snapshot_cursor
        }
        other => panic!("expected SubscribeReady, got {other:?}"),
    };
    assert_eq!(snapshot, daemon.head());
    assert!(matches!(next(&mut inbound).await, In::CaughtUp(c) if c.cursor == snapshot));

    // Unary command over gRPC, its durable receipt replay and lookup.
    let mut mission_client = MissionServiceClient::with_interceptor(channel.clone(), auth.clone());
    let request = queue("Check the offline state too.");
    let receipt = mission_client
        .queue(request.clone())
        .await
        .expect("queue")
        .into_inner();
    assert_accepted(&receipt);
    let replay = mission_client
        .queue(request.clone())
        .await
        .expect("replay")
        .into_inner();
    assert_eq!(replay, receipt);
    let lookup = mission_client
        .get_receipt(v1::ReceiptQuery {
            environment_id: ids::ENV_LOCAL.into(),
            device_id: owner().device,
            client_request_id: receipt.client_request_id.clone(),
        })
        .await
        .expect("lookup")
        .into_inner();
    assert_eq!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(receipt.clone()))
    );

    let delta_cursor = match next(&mut inbound).await {
        In::Delta(delta) => {
            assert_eq!((delta.interest_id.as_str(), delta.generation), ("queue", 1));
            assert!(delta.cursor > snapshot);
            assert!(matches!(
                delta.event.as_ref().and_then(|e| e.change.as_ref()),
                Some(v1::event::Change::QueueItem(_))
            ));
            delta.cursor
        }
        other => panic!("expected DeltaFrame, got {other:?}"),
    };
    let committed = receipt.committed_at.as_ref().expect("cursor").cursor;
    assert!(matches!(next(&mut inbound).await, In::CaughtUp(c) if c.cursor == committed));
    outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Ack(v1::AckFrame {
                cursor: committed,
                interest_id: "queue".into(),
                generation: 1,
            })),
        })
        .await
        .expect("ack");

    // A second interest resumes from its own durable cursor and replays the committed delta.
    outbound
        .send(subscribe("replay", 1, "queue", Some(snapshot)))
        .await
        .expect("resume");
    assert!(
        matches!(next(&mut inbound).await, In::Ready(r) if r.interest_id == "replay" && r.snapshot_cursor == snapshot)
    );
    assert!(
        matches!(next(&mut inbound).await, In::Delta(d) if d.interest_id == "replay" && d.cursor == delta_cursor)
    );
    assert!(
        matches!(next(&mut inbound).await, In::CaughtUp(c) if c.interest_id == "replay" && c.cursor == committed)
    );

    // Retire generation 1 of "queue"; only "replay" observes the next commit.
    outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Close(v1::Close {
                interest_id: "queue".into(),
                generation: 1,
            })),
        })
        .await
        .expect("close");
    let second = mission_client
        .queue(queue("Re-run replay"))
        .await
        .expect("queue 2")
        .into_inner();
    assert_accepted(&second);
    let mut seen = Vec::new();
    loop {
        match next(&mut inbound).await {
            In::Delta(delta) => seen.push(delta.interest_id),
            In::CaughtUp(caught)
                if caught.cursor == second.committed_at.as_ref().expect("cursor").cursor =>
            {
                assert_eq!(caught.interest_id, "replay");
                break;
            }
            In::CaughtUp(_) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
    assert_eq!(seen, ["replay"]);

    drop(outbound);
    drop(inbound);
    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}

type AuthedChannel =
    tonic::service::interceptor::InterceptedService<tonic::transport::Channel, OwnerAuth>;

async fn token_for_harness(routing: &mut RoutingServiceClient<AuthedChannel>) -> String {
    routing
        .list_harnesses(v1::ListHarnessesRequest {
            window: window(5, ""),
        })
        .await
        .expect("harnesses")
        .into_inner()
        .page
        .expect("page")
        .next_page_token
}

fn with_device<T>(value: T, device: &str, credential: Option<&str>) -> tonic::Request<T> {
    let mut request = tonic::Request::new(value);
    request.metadata_mut().insert(
        akort_daemon::server::DEVICE_HEADER,
        device.parse().expect("header"),
    );
    if let Some(credential) = credential {
        request.metadata_mut().insert(
            akort_daemon::server::CREDENTIAL_HEADER,
            credential.parse().expect("header"),
        );
    }
    request
}

fn list_missions_request() -> v1::ListMissionsRequest {
    v1::ListMissionsRequest {
        window: window(10, ""),
    }
}

fn phone_stream_request(
    device: &str,
    credential: Option<&str>,
) -> (
    tokio::sync::mpsc::Sender<v1::ClientFrame>,
    tonic::Request<tokio_stream::wrappers::ReceiverStream<v1::ClientFrame>>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(8);
    let request = with_device(
        tokio_stream::wrappers::ReceiverStream::new(rx),
        device,
        credential,
    );
    (tx, request)
}

#[tokio::test]
async fn paired_devices_need_verified_credentials_on_unary_and_sync_events() {
    let dir = TestDir::new("auth-revoke");
    let daemon = open_seeded(&dir, clock());
    let phone = ids::DEVICE_PHONE;
    let valid = Some(ids::DEVICE_PHONE_CREDENTIAL);
    assert_eq!(
        daemon
            .authenticate(None, None, None, false)
            .expect_err("non-loopback without credentials")
            .code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        daemon
            .authenticate(None, Some("desktop-local"), None, false)
            .expect_err("non-loopback claiming trusted local")
            .code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        daemon
            .authenticate(None, Some(phone), None, true)
            .expect_err("loopback does not vouch for a paired device")
            .code(),
        tonic::Code::Unauthenticated
    );
    let authenticated = daemon
        .authenticate(None, Some(phone), valid, false)
        .expect("remote phone with its credential");
    assert_eq!(authenticated.device, phone);
    assert_eq!(authenticated.principal, "principal-owner");

    let strict_dir = TestDir::new("auth-strict");
    let strict_daemon = akort_daemon::AkortDaemon::open(
        akort_daemon::DaemonConfig::new(strict_dir.path())
            .with_clock(clock())
            .with_atlas_seed()
            .with_trusted_local_device(None),
    )
    .expect("open strict daemon");
    assert_eq!(
        strict_daemon
            .authenticate(None, None, None, true)
            .expect_err("disabled trusted local requires credentials")
            .code(),
        tonic::Code::Unauthenticated
    );
    shutdown(strict_daemon);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");
    let mut missions = MissionServiceClient::new(channel.clone());
    let mut streams = EventStreamServiceClient::new(channel.clone());

    let unknown_unary = missions
        .list_missions(with_device(list_missions_request(), "device-unknown", None))
        .await
        .expect_err("unknown device rejected on unary");
    assert_eq!(unknown_unary.code(), tonic::Code::Unauthenticated);
    let (_unknown_tx, unknown_request) = phone_stream_request("device-unknown", None);
    let unknown_stream = streams
        .sync_events(unknown_request)
        .await
        .expect_err("unknown device rejected on sync_events");
    assert_eq!(unknown_stream.code(), tonic::Code::Unauthenticated);

    // (a) the device ID alone is not a credential.
    let bare_unary = missions
        .list_missions(with_device(list_missions_request(), phone, None))
        .await
        .expect_err("paired phone without credential rejected");
    assert_eq!(bare_unary.code(), tonic::Code::Unauthenticated);
    let (_bare_tx, bare_request) = phone_stream_request(phone, None);
    let bare_stream = streams
        .sync_events(bare_request)
        .await
        .expect_err("paired phone stream without credential rejected");
    assert_eq!(bare_stream.code(), tonic::Code::Unauthenticated);

    // (b) a wrong credential is rejected on both paths.
    let wrong = Some("atlas-credential-device-pixel");
    let wrong_unary = missions
        .list_missions(with_device(list_missions_request(), phone, wrong))
        .await
        .expect_err("wrong credential rejected");
    assert_eq!(wrong_unary.code(), tonic::Code::Unauthenticated);
    let (_wrong_tx, wrong_request) = phone_stream_request(phone, wrong);
    let wrong_stream = streams
        .sync_events(wrong_request)
        .await
        .expect_err("wrong credential rejected on sync_events");
    assert_eq!(wrong_stream.code(), tonic::Code::Unauthenticated);

    // (c) the paired credential succeeds; commands are stamped with the authenticated device only.
    missions
        .list_missions(with_device(list_missions_request(), phone, valid))
        .await
        .expect("paired phone with credential allowed");
    let mut own = queue("phone-own");
    own.meta.as_mut().expect("meta").device_id = phone.into();
    missions
        .queue(with_device(own, phone, valid))
        .await
        .expect("command naming its own device");
    let mut spoofed = queue("phone-spoof");
    spoofed.meta.as_mut().expect("meta").device_id = "device-pixel".into();
    let spoof = missions
        .queue(with_device(spoofed, phone, valid))
        .await
        .expect_err("meta.device_id must match the authenticated device");
    assert_eq!(spoof.code(), tonic::Code::PermissionDenied);
    let mut local_spoof = queue("local-spoof");
    local_spoof.meta.as_mut().expect("meta").device_id = phone.into();
    let local_spoofed = missions
        .queue(owner_request(&daemon, local_spoof))
        .await
        .expect_err("owner cannot claim a paired device");
    assert_eq!(local_spoofed.code(), tonic::Code::PermissionDenied);

    let (phone_tx, phone_request) = phone_stream_request(phone, valid);
    let mut phone_stream = streams
        .sync_events(phone_request)
        .await
        .expect("paired phone stream")
        .into_inner();
    phone_tx
        .send(v1::ClientFrame {
            frame: Some(Out::Subscribe(v1::SubscribeRequest {
                interest_id: "phone-queue".into(),
                generation: 1,
                target: Some(local()),
                collection: "queue".into(),
                filter: String::new(),
                after_cursor: None,
                stream_epoch: Some(daemon.stream_epoch().into()),
                read_proof: None,
                gateway_read_proof: None,
            })),
        })
        .await
        .expect("subscribe");
    assert!(matches!(next(&mut phone_stream).await, In::Ready(_)));
    assert!(matches!(next(&mut phone_stream).await, In::CaughtUp(_)));

    // (d) revocation rejects unary calls and terminates the open stream at once.
    let revoked = EnvironmentServiceClient::with_interceptor(channel.clone(), owner_auth(&daemon))
        .revoke_device(v1::RevokeDeviceRequest {
            meta: meta(local(), 0),
            device_id: phone.into(),
        })
        .await
        .expect("revoke device")
        .into_inner();
    assert_accepted(&revoked);

    let terminated = tokio::time::timeout(Duration::from_secs(5), phone_stream.next())
        .await
        .expect("stream terminated promptly")
        .expect("status frame")
        .expect_err("revoked stream terminates with permission_denied");
    assert_eq!(terminated.code(), tonic::Code::PermissionDenied);
    assert!(terminated.message().contains("device revoked"));

    let unary_after = missions
        .list_missions(with_device(list_missions_request(), phone, valid))
        .await
        .expect_err("revoked device rejected on unary list");
    assert_eq!(unary_after.code(), tonic::Code::PermissionDenied);

    let mut bad_cmd = queue("blocked");
    bad_cmd.meta.as_mut().expect("meta").device_id = phone.into();
    let cmd_after = missions
        .queue(with_device(bad_cmd, phone, valid))
        .await
        .expect_err("revoked device rejected on unary command");
    assert_eq!(cmd_after.code(), tonic::Code::PermissionDenied);

    let (_new_tx, new_request) = phone_stream_request(phone, valid);
    let stream_after = streams
        .sync_events(new_request)
        .await
        .expect_err("revoked device rejected on new sync_events");
    assert_eq!(stream_after.code(), tonic::Code::PermissionDenied);

    drop(phone_tx);
    drop(phone_stream);
    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}

#[tokio::test]
async fn sync_events_filters_deltas_by_interest_target() {
    let dir = TestDir::new("stream-target");
    let daemon = open_seeded(&dir, clock());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");

    let auth = owner_auth(&daemon);
    let (outbound, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(16);
    let mut inbound = EventStreamServiceClient::with_interceptor(channel.clone(), auth.clone())
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("sync")
        .into_inner();

    outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Subscribe(v1::SubscribeRequest {
                interest_id: "live-agents".into(),
                generation: 1,
                target: Some(v1::Target {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..local()
                }),
                collection: "agents".into(),
                filter: String::new(),
                after_cursor: None,
                stream_epoch: Some(daemon.stream_epoch().into()),
                read_proof: None,
                gateway_read_proof: None,
            })),
        })
        .await
        .expect("sub live");
    assert!(matches!(next(&mut inbound).await, In::Ready(_)));
    assert!(matches!(next(&mut inbound).await, In::CaughtUp(_)));

    outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Subscribe(v1::SubscribeRequest {
                interest_id: "coord-queue".into(),
                generation: 1,
                target: Some(v1::Target {
                    thread_id: Some(ids::THREAD_COORDINATOR.into()),
                    ..local()
                }),
                collection: "queue".into(),
                filter: String::new(),
                after_cursor: None,
                stream_epoch: Some(daemon.stream_epoch().into()),
                read_proof: None,
                gateway_read_proof: None,
            })),
        })
        .await
        .expect("sub queue");
    assert!(matches!(next(&mut inbound).await, In::Ready(_)));
    assert!(matches!(next(&mut inbound).await, In::CaughtUp(_)));

    let mut tree = TreeServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut mission_client = MissionServiceClient::with_interceptor(channel.clone(), auth.clone());

    let unrelated_stop = tree
        .stop_agent(v1::StopAgentRequest {
            meta: meta(entity("agent-sr-1"), 0),
            turn_id: String::new(),
        })
        .await
        .expect("stop unrelated")
        .into_inner();
    assert_accepted(&unrelated_stop);
    let unrelated_queue = mission_client
        .queue(v1::QueueRequest {
            meta: meta(entity("agent-sr-1"), 0),
            message_ref: Some(v1::Ref {
                kind: "messages".into(),
                id: "other-mission".into(),
                ..Default::default()
            }),
        })
        .await
        .expect("queue unrelated")
        .into_inner();
    assert_accepted(&unrelated_queue);

    let live_stop = tree
        .stop_agent(v1::StopAgentRequest {
            meta: meta(entity("agent-w001"), 0),
            turn_id: String::new(),
        })
        .await
        .expect("stop live")
        .into_inner();
    assert_accepted(&live_stop);
    let coord_queue = mission_client
        .queue(queue("coord-message"))
        .await
        .expect("queue coord")
        .into_inner();
    assert_accepted(&coord_queue);
    let target_cursor = coord_queue.committed_at.expect("cursor").cursor;

    let mut agent_deltas = Vec::new();
    let mut queue_deltas = Vec::new();
    loop {
        match next(&mut inbound).await {
            In::Delta(d) => match d.event.and_then(|e| e.change) {
                Some(v1::event::Change::Agent(a)) => {
                    agent_deltas.push((d.interest_id, a.r#ref.expect("ref").id));
                }
                Some(v1::event::Change::QueueItem(q)) => {
                    queue_deltas.push((d.interest_id, q.thread_id));
                }
                _ => {}
            },
            In::CaughtUp(c) if c.interest_id == "coord-queue" && c.cursor >= target_cursor => {
                break;
            }
            In::CaughtUp(_) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
    assert_eq!(agent_deltas, [("live-agents".into(), "agent-w001".into())]);
    assert_eq!(
        queue_deltas,
        [("coord-queue".into(), ids::THREAD_COORDINATOR.into())]
    );

    drop(outbound);
    drop(inbound);
    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}

#[test]
fn paging_enforces_byte_budget_on_first_row() {
    let cut = akort_daemon::paging::ReadCut {
        env: ids::ENV_LOCAL.into(),
        epoch: "epoch-test".into(),
        head: 10,
    };
    let oversized = v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: "ti-oversized".into(),
            revision: 1,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        thread_id: ids::THREAD_COORDINATOR.into(),
        turn_id: "turn-1".into(),
        ordinal: 1,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "owner".into(),
            text: "x".repeat(akort_daemon::paging::MAX_PAGE_BYTES + 128),
            continuation_ref: None,
            ..Default::default()
        })),
        ..Default::default()
    };
    let err = akort_daemon::paging::page(
        &cut,
        None,
        "transcript:test",
        vec![("001".into(), &oversized)],
    )
    .expect_err("oversized first row must fail");
    assert_eq!(err.code(), tonic::Code::ResourceExhausted);

    let small = v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: "ti-small".into(),
            revision: 1,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        thread_id: ids::THREAD_COORDINATOR.into(),
        turn_id: "turn-1".into(),
        ordinal: 1,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "owner".into(),
            text: "fits".into(),
            continuation_ref: None,
            ..Default::default()
        })),
        ..Default::default()
    };
    let (page1, info1) = akort_daemon::paging::page(
        &cut,
        None,
        "transcript:test",
        vec![("001".into(), &small), ("002".into(), &oversized)],
    )
    .expect("first page returns small row");
    assert_eq!(page1.len(), 1);
    assert!(info1.has_more);
    let page2_err = akort_daemon::paging::page(
        &cut,
        Some(&v1::Window {
            page: Some(v1::PageRequest {
                page_size: 10,
                page_token: info1.next_page_token,
            }),
            ..Default::default()
        }),
        "transcript:test",
        vec![("001".into(), &small), ("002".into(), &oversized)],
    )
    .expect_err("second page fails on oversized first row");
    assert_eq!(page2_err.code(), tonic::Code::ResourceExhausted);
}

type Frames = akort_daemon::stream::Outbound;

async fn next_local(frames: &mut Frames) -> In {
    tokio::time::timeout(Duration::from_secs(10), frames.next())
        .await
        .expect("frame within deadline")
        .expect("stream open")
        .expect("frame ok")
        .frame
        .expect("frame body")
}

fn open_interest(
    daemon: &std::sync::Arc<akort_daemon::AkortDaemon>,
    thread: &str,
    after_cursor: Option<u64>,
) -> (
    tokio::sync::mpsc::Sender<Result<v1::ClientFrame, tonic::Status>>,
    Frames,
) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<v1::ClientFrame, tonic::Status>>(4);
    let frames = akort_daemon::stream::sync_events(
        daemon.clone(),
        owner(),
        akort_daemon::mesh::ConnCtx::from_peer_transport(akort_daemon::PeerTransport::InProcess),
        tokio_stream::wrappers::ReceiverStream::new(rx),
    );
    tx.try_send(Ok(v1::ClientFrame {
        frame: Some(Out::Subscribe(v1::SubscribeRequest {
            interest_id: format!("thread:{thread}"),
            generation: 1,
            target: Some(v1::Target {
                thread_id: Some(thread.into()),
                ..local()
            }),
            collection: String::new(),
            filter: String::new(),
            after_cursor,
            stream_epoch: Some(daemon.stream_epoch().into()),
            read_proof: None,
            gateway_read_proof: None,
        })),
    }))
    .expect("subscribe");
    (tx, frames)
}

/// Deltas delivered up to the `CaughtUp` frame at `head`, as (kind, id, deleted).
async fn deltas_until(frames: &mut Frames, head: u64) -> Vec<(String, String, bool)> {
    let mut seen = Vec::new();
    loop {
        match next_local(frames).await {
            In::Delta(delta) => {
                let change = delta.event.and_then(|e| e.change).expect("change");
                let (kind, id) = akort_daemon::storage::change_identity(&change);
                seen.push((kind, id, matches!(change, v1::event::Change::Deleted(_))));
            }
            In::CaughtUp(caught) if caught.cursor >= head => return seen,
            _ => {}
        }
    }
}

#[tokio::test]
async fn deleted_queue_and_transcript_rows_reach_only_their_threads_live_and_on_replay() {
    let dir = TestDir::new("stream-delete-scope");
    let daemon = open_seeded(&dir, clock());
    let other_thread = daemon
        .read(|s| {
            s.get::<v1::Agent>(ids::AGENT_CLIENT)
                .map(|a| a.thread_id.clone())
        })
        .expect("client thread");
    assert_ne!(other_thread, ids::THREAD_COORDINATOR);
    let transcript_id = daemon
        .read(|s| {
            s.tables
                .transcript
                .iter()
                .find(|(_, item)| item.thread_id == ids::THREAD_COORDINATOR)
                .map(|(id, _)| id.clone())
        })
        .expect("coordinator transcript item");
    let start = daemon.head();

    let (_coord_tx, mut coord) = open_interest(&daemon, ids::THREAD_COORDINATOR, None);
    let (_other_tx, mut other) = open_interest(&daemon, &other_thread, None);
    for frames in [&mut coord, &mut other] {
        assert!(matches!(next_local(frames).await, In::Ready(_)));
        assert!(matches!(next_local(frames).await, In::CaughtUp(_)));
    }

    let queued = daemon
        .submit(&owner(), queue("scoped-delete"))
        .await
        .expect("queue");
    assert_accepted(&queued);
    let item_id = queued.result.expect("queue ref").id;
    let removed = daemon
        .submit(
            &owner(),
            v1::EditQueueRequest {
                meta: meta(entity(&item_id), 1),
                item_id: item_id.clone(),
                edit: Some(v1::edit_queue_request::Edit::Remove(v1::QueueRemove {})),
                before_id: None,
            },
        )
        .await
        .expect("remove queue item");
    assert_accepted(&removed);
    let doomed = transcript_id.clone();
    daemon
        .host(move |tx| {
            tx.remove::<v1::TranscriptItem>(&doomed);
            Ok(())
        })
        .await
        .expect("host")
        .expect("delete transcript item");
    let head = daemon.head();

    let deleted = |seen: &[(String, String, bool)], kind: &str, id: &str| {
        seen.iter()
            .any(|(k, i, removed)| k == kind && i == id && *removed)
    };
    let live_coord = deltas_until(&mut coord, head).await;
    assert!(deleted(&live_coord, "queue", &item_id));
    assert!(deleted(&live_coord, "transcript", &transcript_id));
    let live_other = deltas_until(&mut other, head).await;
    assert!(
        live_other
            .iter()
            .all(|(kind, _, _)| kind != "queue" && kind != "transcript"),
        "unrelated thread saw {live_other:?}"
    );

    let (_replay_coord_tx, mut replay_coord) =
        open_interest(&daemon, ids::THREAD_COORDINATOR, Some(start));
    let (_replay_other_tx, mut replay_other) = open_interest(&daemon, &other_thread, Some(start));
    for frames in [&mut replay_coord, &mut replay_other] {
        assert!(matches!(next_local(frames).await, In::Ready(_)));
    }
    let replay_coord_seen = deltas_until(&mut replay_coord, head).await;
    let replay_other_seen = deltas_until(&mut replay_other, head).await;
    assert_eq!(
        replay_coord_seen, live_coord,
        "replay filters by the same stored scope"
    );
    assert_eq!(replay_other_seen, live_other);
    shutdown(daemon);
}

#[tokio::test]
async fn plaintext_listener_refuses_non_loopback_without_explicit_opt_in() {
    let dir = TestDir::new("plaintext-remote");
    let daemon = open_seeded(&dir, clock());
    let exposed = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .expect("bind all interfaces");
    let refused = akort_daemon::serve_with_shutdown(exposed, daemon.clone(), async {}).await;
    assert!(
        matches!(
            refused,
            Err(akort_daemon::DaemonError::InsecureListener(addr)) if !addr.ip().is_loopback()
        ),
        "non-loopback plaintext must be refused by default: {refused:?}"
    );
    shutdown(daemon);

    #[cfg(feature = "dev-insecure-plaintext")]
    {
        let opted_dir = TestDir::new("plaintext-remote-opt-in");
        let opted = akort_daemon::AkortDaemon::open(
            akort_daemon::DaemonConfig::new(opted_dir.path())
                .with_clock(clock())
                .with_atlas_seed()
                .with_insecure_plaintext_remote(true),
        )
        .expect("open opted-in daemon");
        let exposed = tokio::net::TcpListener::bind("0.0.0.0:0")
            .await
            .expect("bind all interfaces");
        akort_daemon::serve_with_shutdown(exposed, opted.clone(), async {})
            .await
            .expect("explicit opt-in serves");
        shutdown(opted);
    }
}

#[tokio::test]
async fn unauthenticated_loopback_grpc_calls_are_rejected() {
    let dir = TestDir::new("unauth-loopback");
    let daemon = open_seeded(&dir, clock());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");

    let unary_err = MissionServiceClient::new(channel.clone())
        .list_missions(list_missions_request())
        .await
        .expect_err("unauthenticated loopback unary call must be rejected");
    assert_eq!(unary_err.code(), tonic::Code::Unauthenticated);

    let (_tx, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(4);
    let stream_err = EventStreamServiceClient::new(channel.clone())
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect_err("unauthenticated loopback stream must be rejected");
    assert_eq!(stream_err.code(), tonic::Code::Unauthenticated);

    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}

#[tokio::test]
async fn pairing_persists_only_the_credential_verifier() {
    const DEVICE: &str = "device-tablet";
    const SECRET: &str = "tablet-secret-key-7f3a9c";
    let dir = TestDir::new("pair-redact");
    let daemon = open_seeded(&dir, clock());
    let identity = |key: &str| v1::DeviceIdentity {
        device_id: DEVICE.into(),
        label: "Tablet".into(),
        public_key: key.into(),
        platform_key: "ipados".into(),
        ..Default::default()
    };
    let begun = daemon
        .submit(
            &owner(),
            v1::BeginPairingRequest {
                meta: meta(local(), 0),
                identity: Some(identity(SECRET)),
            },
        )
        .await
        .expect("begin pairing");
    assert_accepted(&begun);
    let pair = v1::PairDeviceRequest {
        meta: meta(local(), 0),
        code_ref: begun.result,
        identity: Some(identity(SECRET)),
    };
    let paired = daemon
        .submit(&owner(), pair.clone())
        .await
        .expect("pair device");
    assert_accepted(&paired);
    assert_eq!(
        daemon.submit(&owner(), pair.clone()).await.expect("replay"),
        paired,
        "replay matches on the redacted ledger bytes"
    );
    let mut other_key = pair;
    other_key.identity = Some(identity("another-secret"));
    assert_rejected(
        &daemon.submit(&owner(), other_key).await.expect("conflict"),
        v1::IssueCode::IdempotencyConflict,
    );

    let holding = |needle: &str| {
        let blob = format!("CAST('{needle}' AS BLOB)");
        count(
            &daemon,
            &format!(
                "SELECT (SELECT COUNT(*) FROM receipts WHERE instr(request, {blob}) > 0 OR instr(receipt, {blob}) > 0)
                      + (SELECT COUNT(*) FROM event_log WHERE instr(body, {blob}) > 0)
                      + (SELECT COUNT(*) FROM entities WHERE instr(body, {blob}) > 0)
                      + (SELECT COUNT(*) FROM state_snapshots WHERE instr(CAST(body AS BLOB), {blob}) > 0)"
            ),
        )
    };
    assert!(holding(DEVICE) >= 2, "the scan can see pairing rows");
    assert_eq!(holding(SECRET), 0, "no raw credential bytes persist");
    assert_eq!(
        count(
            &daemon,
            &format!(
                "SELECT COUNT(*) FROM receipts WHERE method = 'PairDeviceRequest' AND format_version = 1 AND instr(request, CAST('{DEVICE}' AS BLOB)) > 0"
            )
        ),
        1
    );

    let actor = daemon
        .authenticate(None, Some(DEVICE), Some(SECRET), false)
        .expect("paired credential authenticates");
    assert_eq!(actor.device, DEVICE);
    let stored = daemon
        .read(|s| s.internal.device_credentials.get(DEVICE).cloned())
        .expect("verifier");
    assert_eq!(
        stored,
        akort_daemon::daemon::credential_digest(DEVICE, SECRET)
    );
    assert_eq!(
        daemon
            .authenticate(None, Some(DEVICE), Some(&stored), false)
            .expect_err("the stored verifier is not itself a credential")
            .code(),
        tonic::Code::Unauthenticated
    );
    shutdown(daemon);
}

#[tokio::test]
async fn legacy_pairing_credentials_are_upgraded_and_scrubbed_on_open() {
    use prost::Message;
    use sha2::Digest;

    const DEVICE: &str = "device-legacy-tablet";
    const SECRET: &str = "legacy-tablet-secret-9e41b2";
    const ORPHAN: &str = "device-legacy-orphan";
    const ORPHAN_SECRET: &str = "legacy-orphan-secret-4c88d1";

    let legacy_sha256 = |raw: &str| -> String {
        sha2::Sha256::digest(raw.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };

    let dir = TestDir::new("legacy-pair-scrub");
    let daemon = open_seeded(&dir, clock());
    let db_path = daemon.database_path().to_path_buf();
    let head = daemon.head();
    let identity = |dev: &str, key: &str| v1::DeviceIdentity {
        device_id: dev.into(),
        label: "Legacy Tablet".into(),
        public_key: key.into(),
        platform_key: "ipados".into(),
        ..Default::default()
    };
    let begin_req = v1::BeginPairingRequest {
        meta: meta(local(), 0),
        identity: Some(identity(DEVICE, SECRET)),
    };
    let begin_rid = begin_req
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let begin_receipt = v1::Receipt {
        client_request_id: begin_rid.clone(),
        target: Some(local()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        result: Some(v1::Ref {
            kind: "pairing_codes".into(),
            id: "pair-legacy-01".into(),
            revision: 1,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        ..Default::default()
    };
    let pair_req = v1::PairDeviceRequest {
        meta: meta(local(), 0),
        code_ref: begin_receipt.result.clone(),
        identity: Some(identity(DEVICE, SECRET)),
    };
    let pair_rid = pair_req
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let pair_receipt = v1::Receipt {
        client_request_id: pair_rid.clone(),
        target: Some(local()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        result: Some(v1::Ref {
            kind: "devices".into(),
            id: DEVICE.into(),
            revision: 1,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        ..Default::default()
    };
    shutdown(daemon);

    {
        let conn = rusqlite::Connection::open(&db_path).expect("open sqlite for legacy seed");
        let begin_raw = begin_req.encode_to_vec();
        let pair_raw = pair_req.encode_to_vec();
        let legacy_target = akort_daemon::storage::canonical_legacy_target(Some(&local()));
        conn.execute(
            "INSERT INTO receipts (actor, environment_id, client_request_id, device_id, method, digest, request, receipt, committed_cursor, format_version, owner_epoch, legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, ?10, 1, 1)",
            rusqlite::params![
                owner().principal,
                ids::ENV_LOCAL,
                begin_rid,
                owner().device,
                "BeginPairingRequest",
                akort_daemon::clock::digest_hex(&[b"BeginPairingRequest", &begin_raw]),
                begin_raw,
                begin_receipt.encode_to_vec(),
                (head + 1) as i64,
                legacy_target,
            ],
        )
        .expect("seed legacy begin receipt");
        conn.execute(
            "INSERT INTO receipts (actor, environment_id, client_request_id, device_id, method, digest, request, receipt, committed_cursor, format_version, owner_epoch, legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, ?10, 1, 1)",
            rusqlite::params![
                owner().principal,
                ids::ENV_LOCAL,
                pair_rid,
                owner().device,
                "PairDeviceRequest",
                akort_daemon::clock::digest_hex(&[b"PairDeviceRequest", &pair_raw]),
                pair_raw,
                pair_receipt.encode_to_vec(),
                (head + 2) as i64,
                legacy_target,
            ],
        )
        .expect("seed legacy pair receipt");
        for dev_id in [DEVICE, ORPHAN] {
            let device = v1::Device {
                r#ref: Some(v1::Ref {
                    kind: "devices".into(),
                    id: dev_id.into(),
                    revision: 1,
                    environment_id: ids::ENV_LOCAL.into(),
                }),
                label: dev_id.into(),
                principal_id: owner().principal,
                platform_key: "ipados".into(),
                revoked: false,
                ..Default::default()
            };
            conn.execute(
                "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('devices', ?1, ?2, ?3)",
                rusqlite::params![dev_id, device.encode_to_vec(), (head + 2) as i64],
            )
            .expect("seed legacy device entity");
        }
        let raw_snapshot: String = conn
            .query_row(
                "SELECT body FROM state_snapshots WHERE key = 'internal'",
                [],
                |row| row.get(0),
            )
            .expect("read internal snapshot");
        let mut snapshot: serde_json::Value =
            serde_json::from_str(&raw_snapshot).expect("parse snapshot");
        let obj = snapshot.as_object_mut().expect("snapshot object");
        obj.remove("credential_verifier_version");
        obj.remove("devices_requiring_repair");
        let creds = obj
            .get_mut("device_credentials")
            .and_then(|v| v.as_object_mut())
            .expect("device_credentials map");
        creds.insert(
            DEVICE.into(),
            serde_json::Value::String(legacy_sha256(SECRET)),
        );
        creds.insert(
            ORPHAN.into(),
            serde_json::Value::String(legacy_sha256(ORPHAN_SECRET)),
        );
        conn.execute(
            "UPDATE state_snapshots SET body = ?1 WHERE key = 'internal'",
            rusqlite::params![serde_json::to_string(&snapshot).expect("serialize snapshot")],
        )
        .expect("write legacy snapshot");
        let seeded_raw: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM receipts WHERE instr(request, CAST(?1 AS BLOB)) > 0",
                rusqlite::params![SECRET],
                |row| row.get(0),
            )
            .expect("confirm raw secret present before open");
        assert_eq!(
            seeded_raw, 2,
            "both legacy receipts hold raw secret before upgrade"
        );
    }

    let daemon = open_seeded(&dir, clock());
    let holding = |daemon: &akort_daemon::AkortDaemon, needle: &str| {
        let blob = format!("CAST('{needle}' AS BLOB)");
        count(
            daemon,
            &format!(
                "SELECT (SELECT COUNT(*) FROM receipts WHERE instr(request, {blob}) > 0 OR instr(receipt, {blob}) > 0)
                      + (SELECT COUNT(*) FROM event_log WHERE instr(body, {blob}) > 0)
                      + (SELECT COUNT(*) FROM entities WHERE instr(body, {blob}) > 0)
                      + (SELECT COUNT(*) FROM state_snapshots WHERE instr(CAST(body AS BLOB), {blob}) > 0)"
            ),
        )
    };
    assert!(holding(&daemon, DEVICE) >= 2, "scan can see device rows");
    assert_eq!(
        holding(&daemon, SECRET),
        0,
        "zero raw secret bytes in SQL tables"
    );
    assert_eq!(
        holding(&daemon, ORPHAN_SECRET),
        0,
        "zero orphan secret bytes in SQL tables"
    );
    let raw_file = std::fs::read(daemon.database_path()).expect("read sqlite file");
    assert!(
        !raw_file
            .windows(SECRET.len())
            .any(|window| window == SECRET.as_bytes()),
        "zero raw secret bytes in SQLite file after vacuum"
    );

    assert_eq!(
        daemon
            .submit(&owner(), pair_req.clone())
            .await
            .expect("replay legacy pair"),
        pair_receipt,
        "replaying original PairDeviceRequest matches scrubbed ledger bytes"
    );
    assert_eq!(
        daemon
            .submit(&owner(), begin_req.clone())
            .await
            .expect("replay legacy begin"),
        begin_receipt,
        "replaying original BeginPairingRequest matches scrubbed ledger bytes"
    );
    let mut wrong_replay = pair_req.clone();
    wrong_replay.identity = Some(identity(DEVICE, "different-secret"));
    assert_rejected(
        &daemon
            .submit(&owner(), wrong_replay)
            .await
            .expect("conflict replay"),
        v1::IssueCode::IdempotencyConflict,
    );

    let actor = daemon
        .authenticate(None, Some(DEVICE), Some(SECRET), false)
        .expect("upgraded device authenticates seamlessly");
    assert_eq!(actor.device, DEVICE);
    assert_eq!(
        daemon.read(|s| s.internal.device_credentials.get(DEVICE).cloned()),
        Some(akort_daemon::daemon::credential_digest(DEVICE, SECRET))
    );

    let orphan_err = daemon
        .authenticate(None, Some(ORPHAN), Some(ORPHAN_SECRET), false)
        .expect_err("unrecoverable legacy verifier requires re-pairing");
    assert_eq!(orphan_err.code(), tonic::Code::Unauthenticated);
    assert!(
        orphan_err.message().contains("re-pairing"),
        "expected re-pairing error, got {orphan_err:?}"
    );
    assert!(daemon.read(|s| s.internal.devices_requiring_repair.contains(ORPHAN)));
    assert!(daemon.read(|s| !s.internal.device_credentials.contains_key(ORPHAN)));

    let repair_begin = daemon
        .submit(
            &owner(),
            v1::BeginPairingRequest {
                meta: meta(local(), 0),
                identity: Some(identity(ORPHAN, "new-orphan-secret")),
            },
        )
        .await
        .expect("re-pair begin");
    assert_accepted(&repair_begin);
    let repair_done = daemon
        .submit(
            &owner(),
            v1::PairDeviceRequest {
                meta: meta(local(), 0),
                code_ref: repair_begin.result,
                identity: Some(identity(ORPHAN, "new-orphan-secret")),
            },
        )
        .await
        .expect("re-pair finish");
    assert_accepted(&repair_done);
    assert!(daemon.read(|s| !s.internal.devices_requiring_repair.contains(ORPHAN)));
    assert_eq!(
        daemon
            .authenticate(None, Some(ORPHAN), Some("new-orphan-secret"), false)
            .expect("re-paired device authenticates")
            .device,
        ORPHAN
    );
    shutdown(daemon);

    let reopened = open_seeded(&dir, clock());
    assert_eq!(
        reopened
            .authenticate(None, Some(DEVICE), Some(SECRET), false)
            .expect("idempotent reopen preserves upgraded credential")
            .device,
        DEVICE
    );
    assert_eq!(
        reopened
            .submit(&owner(), pair_req)
            .await
            .expect("replay after second reopen"),
        pair_receipt
    );
    shutdown(reopened);
}

fn stage_message(target: v1::Target, text: &str) -> v1::StageBatchRequest {
    v1::StageBatchRequest {
        meta: meta(target, 0),
        batch_id: rid(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: akort_daemon::staging::digest(text.as_bytes()),
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
    }
}

#[tokio::test]
async fn queue_and_edit_queue_enforce_staged_targets_and_one_canonical_thread() {
    let dir = TestDir::new("queue-staged-target");
    let daemon = open_seeded(&dir, clock());
    let client_thread = daemon
        .read(|s| {
            s.get::<v1::Agent>(ids::AGENT_CLIENT)
                .map(|a| a.thread_id.clone())
        })
        .expect("client thread");
    let thread_target = |agent: &str, thread: &str| v1::Target {
        entity_id: Some(agent.into()),
        thread_id: Some(thread.into()),
        ..local()
    };
    let canonical_thread_target = |mission_id: &str, agent: &str, thread: &str| v1::Target {
        mission_id: Some(mission_id.into()),
        ..thread_target(agent, thread)
    };
    let coordinator = thread_target(ids::AGENT_COORDINATOR, ids::THREAD_COORDINATOR);
    let canonical_coordinator = canonical_thread_target(
        ids::MISSION_LIVE,
        ids::AGENT_COORDINATOR,
        ids::THREAD_COORDINATOR,
    );
    let client = thread_target(ids::AGENT_CLIENT, &client_thread);
    let canonical_client =
        canonical_thread_target(ids::MISSION_LIVE, ids::AGENT_CLIENT, &client_thread);
    let wrong_mission_coord = canonical_thread_target(
        ids::MISSION_SEARCH,
        ids::AGENT_COORDINATOR,
        ids::THREAD_COORDINATOR,
    );
    let stage = |target: v1::Target, text: &str| {
        let daemon = daemon.clone();
        let request = stage_message(target, text);
        async move {
            let sealed = daemon.submit(&owner(), request).await.expect("stage");
            assert_accepted(&sealed);
            sealed.result.expect("sealed ref")
        }
    };
    let queue_to = |target: v1::Target, message: v1::Ref| v1::QueueRequest {
        meta: meta(target, 0),
        message_ref: Some(message),
    };
    let for_coordinator = stage(canonical_coordinator, "for the coordinator").await;
    let for_client = stage(canonical_client, "for the client").await;
    let for_wrong_mission = stage(wrong_mission_coord.clone(), "for search mission").await;

    let cross_target = daemon
        .submit(&owner(), queue_to(client.clone(), for_coordinator.clone()))
        .await
        .expect("cross-target queue");
    assert_rejected(&cross_target, v1::IssueCode::PermissionDenied);
    let cross_mission = daemon
        .submit(
            &owner(),
            queue_to(coordinator.clone(), for_wrong_mission.clone()),
        )
        .await
        .expect("cross-mission queue batch");
    assert_rejected(&cross_mission, v1::IssueCode::PermissionDenied);
    let contradictory_mission = daemon
        .submit(&owner(), queue_to(wrong_mission_coord, for_wrong_mission))
        .await
        .expect("contradictory mission queue");
    assert_rejected(&contradictory_mission, v1::IssueCode::InvalidArgument);
    let inconsistent = daemon
        .submit(
            &owner(),
            queue_to(
                thread_target(ids::AGENT_COORDINATOR, &client_thread),
                for_coordinator.clone(),
            ),
        )
        .await
        .expect("inconsistent queue target");
    assert_rejected(&inconsistent, v1::IssueCode::InvalidArgument);
    let queued = daemon
        .submit(&owner(), queue_to(coordinator, for_coordinator))
        .await
        .expect("queue");
    assert_accepted(&queued);
    let item_id = queued.result.expect("queue ref").id;

    let edit = |target: v1::Target, message: v1::Ref| {
        let revision = daemon
            .read(|s| {
                s.get::<v1::QueueItem>(&item_id)
                    .and_then(|i| i.r#ref.clone())
            })
            .expect("item")
            .revision;
        v1::EditQueueRequest {
            meta: meta(target, revision),
            item_id: item_id.clone(),
            edit: Some(v1::edit_queue_request::Edit::ReplaceMessageRef(message)),
            before_id: None,
        }
    };
    let item_target = |thread: &str| v1::Target {
        entity_id: Some(item_id.clone()),
        thread_id: Some(thread.into()),
        ..local()
    };
    let cross_edit = daemon
        .submit(
            &owner(),
            edit(item_target(ids::THREAD_COORDINATOR), for_client),
        )
        .await
        .expect("cross-target edit");
    assert_rejected(&cross_edit, v1::IssueCode::PermissionDenied);

    let spoofed_scope = v1::Target {
        node_id: Some("node-other".into()),
        ..local()
    };
    let for_spoofed_scope = stage(spoofed_scope.clone(), "smuggled body").await;
    let smuggled_edit = daemon
        .submit(&owner(), edit(spoofed_scope, for_spoofed_scope))
        .await
        .expect("spoofed request target must not bypass stored queue item scope");
    assert_rejected(&smuggled_edit, v1::IssueCode::PermissionDenied);

    let environment_wide = stage(local(), "replacement").await;
    let wrong_thread = daemon
        .submit(
            &owner(),
            edit(item_target(&client_thread), environment_wide.clone()),
        )
        .await
        .expect("edit naming another thread");
    assert_rejected(&wrong_thread, v1::IssueCode::InvalidArgument);
    let replaced = daemon
        .submit(
            &owner(),
            edit(
                item_target(ids::THREAD_COORDINATOR),
                environment_wide.clone(),
            ),
        )
        .await
        .expect("edit");
    assert_accepted(&replaced);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::QueueItem>(&item_id)
            .and_then(|i| i.message_ref.clone())),
        Some(environment_wide)
    );

    let canonical_item_target = v1::Target {
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(item_id.clone()),
        ..local()
    };
    let for_item = stage(canonical_item_target, "item-scoped replacement").await;
    let scoped_replaced = daemon
        .submit(
            &owner(),
            edit(item_target(ids::THREAD_COORDINATOR), for_item.clone()),
        )
        .await
        .expect("canonical item-scoped edit");
    assert_accepted(&scoped_replaced);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::QueueItem>(&item_id)
            .and_then(|i| i.message_ref.clone())),
        Some(for_item)
    );
    shutdown(daemon);
}

fn open_mission_interest(
    daemon: &std::sync::Arc<akort_daemon::AkortDaemon>,
    after_cursor: Option<u64>,
) -> (
    tokio::sync::mpsc::Sender<Result<v1::ClientFrame, tonic::Status>>,
    Frames,
) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<v1::ClientFrame, tonic::Status>>(4);
    let frames = akort_daemon::stream::sync_events(
        daemon.clone(),
        owner(),
        akort_daemon::mesh::ConnCtx::from_peer_transport(akort_daemon::PeerTransport::InProcess),
        tokio_stream::wrappers::ReceiverStream::new(rx),
    );
    tx.try_send(Ok(v1::ClientFrame {
        frame: Some(Out::Subscribe(v1::SubscribeRequest {
            interest_id: "mission-agents".into(),
            generation: 1,
            target: Some(mission(ids::MISSION_LIVE)),
            collection: "agents".into(),
            filter: String::new(),
            after_cursor,
            stream_epoch: Some(daemon.stream_epoch().into()),
            read_proof: None,
            gateway_read_proof: None,
        })),
    }))
    .expect("subscribe");
    (tx, frames)
}

#[tokio::test]
async fn spawned_queued_child_reaches_mission_interest_live_and_on_replay() {
    let dir = TestDir::new("spawn-scope");
    let daemon = open_seeded(&dir, clock());
    daemon
        .host(|tx| {
            let pool = v1::Pool {
                r#ref: Some(tx.make_ref("pools", "empty-pool", 1)),
                pool_key: "empty-pool".into(),
                harness_key: ids::HARNESS_CODEX.into(),
                label: "Empty".into(),
                account_count: 0,
            };
            tx.put(pool);
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed an account-less pool");
    let start = daemon.head();
    let (_live_tx, mut live) = open_mission_interest(&daemon, None);
    assert!(matches!(next_local(&mut live).await, In::Ready(_)));
    assert!(matches!(next_local(&mut live).await, In::CaughtUp(_)));

    let spawned = daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: "researcher".into(),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "guided".into(),
                    ..Default::default()
                }),
                route_ref: Some(v1::Ref {
                    kind: "pools".into(),
                    id: "empty-pool".into(),
                    ..Default::default()
                }),
                wave_id: None,
                expected_wave_generation: None,
                stages: Vec::new(),
                ..Default::default()
            },
        )
        .await
        .expect("spawn");
    assert_accepted(&spawned);
    let child = spawned.result.expect("agent ref").id;
    assert_eq!(
        daemon.read(|s| s.get::<v1::Agent>(&child).and_then(|a| a.state)),
        Some(v1::AgentState::Queued as i32)
    );
    let head = daemon.head();

    let reached = |seen: &[(String, String, bool)]| {
        seen.iter()
            .any(|(kind, id, _)| kind == "agents" && id == &child)
    };
    let live_seen = deltas_until(&mut live, head).await;
    assert!(
        reached(&live_seen),
        "live interest missed {child}: {live_seen:?}"
    );
    let (_replay_tx, mut replay) = open_mission_interest(&daemon, Some(start));
    assert!(matches!(next_local(&mut replay).await, In::Ready(_)));
    let replay_seen = deltas_until(&mut replay, head).await;
    assert!(
        reached(&replay_seen),
        "replay missed {child}: {replay_seen:?}"
    );
    assert_eq!(replay_seen, live_seen, "replay filters by the stored scope");
    shutdown(daemon);
}

#[tokio::test]
async fn legacy_sha256_shaped_secret_is_unconditionally_scrubbed_by_format_version() {
    use prost::Message;
    use sha2::Digest;

    const DEVICE: &str = "device-sha256-secret";
    const SECRET: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let legacy_sha256 = |raw: &str| -> String {
        sha2::Sha256::digest(raw.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };

    let dir = TestDir::new("legacy-sha256-shaped-scrub");
    let daemon = open_seeded(&dir, clock());
    let db_path = daemon.database_path().to_path_buf();
    let head = daemon.head();
    let identity = |key: &str| v1::DeviceIdentity {
        device_id: DEVICE.into(),
        label: "Sha256 Shaped".into(),
        public_key: key.into(),
        platform_key: "ipados".into(),
        ..Default::default()
    };
    let begin_req = v1::BeginPairingRequest {
        meta: meta(local(), 0),
        identity: Some(identity(SECRET)),
    };
    let begin_rid = begin_req
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let begin_receipt = v1::Receipt {
        client_request_id: begin_rid.clone(),
        target: Some(local()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        result: Some(v1::Ref {
            kind: "pairing_codes".into(),
            id: "pair-sha256-01".into(),
            revision: 1,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        ..Default::default()
    };
    let pair_req = v1::PairDeviceRequest {
        meta: meta(local(), 0),
        code_ref: begin_receipt.result.clone(),
        identity: Some(identity(SECRET)),
    };
    let pair_rid = pair_req
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let pair_receipt = v1::Receipt {
        client_request_id: pair_rid.clone(),
        target: Some(local()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        result: Some(v1::Ref {
            kind: "devices".into(),
            id: DEVICE.into(),
            revision: 1,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        ..Default::default()
    };
    shutdown(daemon);

    {
        let conn = rusqlite::Connection::open(&db_path).expect("open sqlite");
        let begin_raw = begin_req.encode_to_vec();
        let pair_raw = pair_req.encode_to_vec();
        let legacy_target = akort_daemon::storage::canonical_legacy_target(Some(&local()));
        conn.execute(
            "INSERT INTO receipts (actor, environment_id, client_request_id, device_id, method, digest, request, receipt, committed_cursor, format_version, owner_epoch, legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, ?10, 1, 1)",
            rusqlite::params![
                owner().principal,
                ids::ENV_LOCAL,
                begin_rid,
                owner().device,
                "BeginPairingRequest",
                akort_daemon::clock::digest_hex(&[b"BeginPairingRequest", &begin_raw]),
                begin_raw,
                begin_receipt.encode_to_vec(),
                (head + 1) as i64,
                legacy_target,
            ],
        )
        .expect("seed format_version=0 begin");
        conn.execute(
            "INSERT INTO receipts (actor, environment_id, client_request_id, device_id, method, digest, request, receipt, committed_cursor, format_version, owner_epoch, legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, ?10, 1, 1)",
            rusqlite::params![
                owner().principal,
                ids::ENV_LOCAL,
                pair_rid,
                owner().device,
                "PairDeviceRequest",
                akort_daemon::clock::digest_hex(&[b"PairDeviceRequest", &pair_raw]),
                pair_raw,
                pair_receipt.encode_to_vec(),
                (head + 2) as i64,
                legacy_target,
            ],
        )
        .expect("seed format_version=0 pair");
        let device = v1::Device {
            r#ref: Some(v1::Ref {
                kind: "devices".into(),
                id: DEVICE.into(),
                revision: 1,
                environment_id: ids::ENV_LOCAL.into(),
            }),
            label: DEVICE.into(),
            principal_id: owner().principal,
            platform_key: "ipados".into(),
            revoked: false,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('devices', ?1, ?2, ?3)",
            rusqlite::params![DEVICE, device.encode_to_vec(), (head + 2) as i64],
        )
        .expect("seed device entity");
        let raw_snapshot: String = conn
            .query_row(
                "SELECT body FROM state_snapshots WHERE key = 'internal'",
                [],
                |row| row.get(0),
            )
            .expect("read snapshot");
        let mut snapshot: serde_json::Value =
            serde_json::from_str(&raw_snapshot).expect("parse snapshot");
        let obj = snapshot.as_object_mut().expect("snapshot object");
        obj.remove("credential_verifier_version");
        obj.get_mut("device_credentials")
            .and_then(|v| v.as_object_mut())
            .expect("device_credentials")
            .insert(
                DEVICE.into(),
                serde_json::Value::String(legacy_sha256(SECRET)),
            );
        conn.execute(
            "UPDATE state_snapshots SET body = ?1 WHERE key = 'internal'",
            rusqlite::params![serde_json::to_string(&snapshot).expect("serialize")],
        )
        .expect("write snapshot");
    }

    let daemon = open_seeded(&dir, clock());
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM receipts WHERE method IN ('BeginPairingRequest', 'PairDeviceRequest') AND format_version = 0"
        ),
        0,
        "all legacy pairing receipts upgraded to format_version = 1"
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM receipts WHERE method IN ('BeginPairingRequest', 'PairDeviceRequest') AND format_version = 1"
        ),
        2
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM meta WHERE key = 'credential_scrub_pending' AND value = '0'"
        ),
        1
    );
    let blob = format!("CAST('{SECRET}' AS BLOB)");
    assert_eq!(
        count(
            &daemon,
            &format!(
                "SELECT (SELECT COUNT(*) FROM receipts WHERE instr(request, {blob}) > 0 OR instr(receipt, {blob}) > 0)
                      + (SELECT COUNT(*) FROM event_log WHERE instr(body, {blob}) > 0)
                      + (SELECT COUNT(*) FROM entities WHERE instr(body, {blob}) > 0)
                      + (SELECT COUNT(*) FROM state_snapshots WHERE instr(CAST(body AS BLOB), {blob}) > 0)"
            )
        ),
        0,
        "zero raw sha256-shaped secret bytes in SQL"
    );
    let contains_secret = |path: &std::path::Path| -> bool {
        std::fs::read(path)
            .map(|bytes| bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()))
            .unwrap_or(false)
    };
    let wal_path = std::path::PathBuf::from(format!("{}-wal", daemon.database_path().display()));
    assert!(
        !contains_secret(daemon.database_path()),
        "zero raw secret bytes in SQLite file"
    );
    assert!(
        !contains_secret(&wal_path),
        "zero raw secret bytes in WAL file"
    );

    assert_eq!(
        daemon
            .submit(&owner(), pair_req.clone())
            .await
            .expect("replay pair"),
        pair_receipt
    );
    assert_eq!(
        daemon
            .submit(&owner(), begin_req)
            .await
            .expect("replay begin"),
        begin_receipt
    );
    assert_eq!(
        daemon
            .authenticate(None, Some(DEVICE), Some(SECRET), false)
            .expect("sha256-shaped secret authenticates")
            .device,
        DEVICE
    );
    let stored = daemon
        .read(|s| s.internal.device_credentials.get(DEVICE).cloned())
        .expect("canonical verifier");
    assert_eq!(
        stored,
        akort_daemon::daemon::credential_digest(DEVICE, SECRET)
    );
    shutdown(daemon);

    let reopened = open_seeded(&dir, clock());
    assert_eq!(
        reopened
            .authenticate(None, Some(DEVICE), Some(SECRET), false)
            .expect("second reopen does not double-hash format_version=1 receipt")
            .device,
        DEVICE
    );
    assert_eq!(
        reopened
            .submit(&owner(), pair_req)
            .await
            .expect("replay after second reopen"),
        pair_receipt
    );
    shutdown(reopened);
}

#[tokio::test]
async fn pending_credential_scrub_flag_retries_compaction_when_receipts_are_already_v1() {
    const SENTINEL: &str = "uncompacted-scrub-sentinel-8a4f2c91d0e7";

    let dir = TestDir::new("pending-scrub-retry");
    let daemon = open_seeded(&dir, clock());
    let db_path = daemon.database_path().to_path_buf();
    let begun = daemon
        .submit(
            &owner(),
            v1::BeginPairingRequest {
                meta: meta(local(), 0),
                identity: Some(v1::DeviceIdentity {
                    device_id: "device-v1".into(),
                    label: "V1".into(),
                    public_key: "v1-secret".into(),
                    platform_key: "ipados".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("begin");
    assert_accepted(&begun);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM receipts WHERE format_version < 1"
        ),
        0
    );
    shutdown(daemon);

    {
        let conn = rusqlite::Connection::open(&db_path).expect("open sqlite");
        conn.pragma_update(None, "secure_delete", "OFF")
            .expect("disable secure_delete to leave deleted sentinel bytes in freelist");
        let payload = format!("{SENTINEL}{}", "x".repeat(4096));
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('stale_sentinel', ?1)",
            rusqlite::params![payload],
        )
        .expect("insert sentinel");
        conn.execute("DELETE FROM meta WHERE key = 'stale_sentinel'", [])
            .expect("delete sentinel");
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('credential_scrub_pending', '1')
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [],
        )
        .expect("mark credential_scrub_pending=1");
    }

    let raw_before = std::fs::read(&db_path).expect("read sqlite before reopen");
    assert!(
        raw_before
            .windows(SENTINEL.len())
            .any(|w| w == SENTINEL.as_bytes()),
        "deleted sentinel bytes must be present on disk before compaction"
    );

    let reopened = open_seeded(&dir, clock());
    assert_eq!(
        count(
            &reopened,
            "SELECT COUNT(*) FROM receipts WHERE format_version < 1"
        ),
        0
    );
    assert_eq!(
        count(
            &reopened,
            "SELECT COUNT(*) FROM meta WHERE key = 'credential_scrub_pending' AND value = '0'"
        ),
        1,
        "pending flag must be cleared to '0' after verified compaction"
    );
    let raw_after = std::fs::read(reopened.database_path()).expect("read sqlite after reopen");
    assert!(
        !raw_after
            .windows(SENTINEL.len())
            .any(|w| w == SENTINEL.as_bytes()),
        "VACUUM must remove stale bytes even when all receipts were already format_version=1"
    );
    let wal_path = std::path::PathBuf::from(format!("{}-wal", reopened.database_path().display()));
    if let Ok(wal_bytes) = std::fs::read(&wal_path) {
        assert!(
            !wal_bytes
                .windows(SENTINEL.len())
                .any(|w| w == SENTINEL.as_bytes()),
            "verified wal_checkpoint(TRUNCATE) must leave zero sentinel bytes in WAL"
        );
    }
    shutdown(reopened);
}

#[tokio::test]
async fn create_mission_steer_restart_watcher_queue_mcp_and_typed_sync_events() {
    let dir = TestDir::new("live-ui-commands");
    let daemon = open_seeded(&dir, clock());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");

    let auth = owner_auth(&daemon);
    let mut missions = MissionServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut tree = TreeServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut routing = RoutingServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut prs = PrServiceClient::with_interceptor(channel.clone(), auth.clone());

    let long_goal = format!("  {}  ", "a".repeat(95));
    let project_target = v1::Target {
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..local()
    };
    let created = missions
        .create_mission(v1::CreateMissionRequest {
            meta: meta(project_target, 0),
            goal: long_goal,
            stages_ref: None,
            runtime_mode: Some(v1::RuntimeMode::FullAccess as i32),
            interaction_mode: Some(v1::InteractionMode::Default as i32),
            worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
            title: None,
            initial_route: Some(v1::RouteTarget {
                environment_id: ids::ENV_LOCAL.into(),
                harness_key: ids::HARNESS_CODEX.into(),
                model_key: ids::MODEL_GPT5.into(),
                pool_key: ids::POOL_CODEX_ATLAS.into(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
        })
        .await
        .expect("create mission")
        .into_inner();
    assert_eq!(phase(&created), v1::ReceiptPhase::Completed);
    assert_eq!(created.revision, 1);
    let mission_id = created.result.as_ref().expect("mission ref").id.clone();
    let stored_mission = daemon
        .read(|s| s.get::<v1::Mission>(&mission_id).cloned())
        .expect("stored mission");
    assert_eq!(
        stored_mission.r#ref.as_ref().map(|r| r.revision),
        Some(created.revision)
    );
    assert_eq!(stored_mission.title.chars().count(), 80);
    assert_eq!(
        stored_mission
            .counts
            .as_ref()
            .map(|c| (c.running, c.waiting, c.done)),
        Some((1, 0, 0))
    );
    let root_id = stored_mission.root_id.clone();
    let root_agent = daemon
        .read(|s| s.get::<v1::Agent>(&root_id).cloned())
        .expect("root agent");
    assert!(daemon.read(|s| {
        s.internal
            .agents
            .get(&root_id)
            .is_some_and(|m| m.turn_settled)
    }));
    assert!(daemon.read(|s| s.get::<v1::Pin>(&root_id).is_some()));
    let goal_items: Vec<v1::TranscriptItem> = daemon.read(|s| {
        s.tables
            .transcript
            .values()
            .filter(|t| t.thread_id == root_agent.thread_id)
            .cloned()
            .collect()
    });
    assert_eq!(goal_items.len(), 1);
    assert!(matches!(
        goal_items[0].body.as_ref(),
        Some(v1::transcript_item::Body::Text(seg))
            if seg.author_role == Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32)
    ));

    // Queue text_preview + EditQueue(ReplaceMessageRef, Move) returning moved_ref & moved_rev.
    let q_target = v1::Target {
        entity_id: Some(root_id.clone()),
        thread_id: Some(root_agent.thread_id.clone()),
        ..local()
    };
    let body_1 = b"Promote this follow-up instruction".to_vec();
    let staged_1 = missions
        .stage_batch(v1::StageBatchRequest {
            meta: meta(q_target.clone(), 0),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: akort_daemon::staging::digest(&body_1),
            chunk: body_1,
            final_chunk: true,
        })
        .await
        .expect("stage queue body")
        .into_inner();
    assert_accepted(&staged_1);
    let q1 = missions
        .queue(v1::QueueRequest {
            meta: meta(q_target.clone(), 0),
            message_ref: staged_1.result.clone(),
        })
        .await
        .expect("queue 1")
        .into_inner();
    assert_accepted(&q1);
    let q1_id = q1.result.as_ref().expect("q1 ref").id.clone();
    assert_eq!(
        daemon
            .read(|s| s
                .get::<v1::QueueItem>(&q1_id)
                .map(|i| i.text_preview.clone()))
            .as_deref(),
        Some("Promote this follow-up instruction")
    );
    let q2 = missions
        .queue(v1::QueueRequest {
            meta: meta(q_target.clone(), 0),
            message_ref: Some(v1::Ref {
                kind: "messages".into(),
                id: "Second queued note".into(),
                ..Default::default()
            }),
        })
        .await
        .expect("queue 2")
        .into_inner();
    assert_accepted(&q2);
    let q2_id = q2.result.as_ref().expect("q2 ref").id.clone();
    let moved = missions
        .edit_queue(v1::EditQueueRequest {
            meta: meta(entity(&q2_id), 1),
            item_id: q2_id.clone(),
            edit: Some(v1::edit_queue_request::Edit::Move(v1::QueueMove {})),
            before_id: Some(q1_id.clone()),
        })
        .await
        .expect("move queue item")
        .into_inner();
    assert_accepted(&moved);
    let stored_q2_rev = daemon
        .read(|s| {
            s.get::<v1::QueueItem>(&q2_id)
                .and_then(|i| i.r#ref.as_ref().map(|r| r.revision))
        })
        .expect("q2 rev");
    assert_eq!(moved.revision, stored_q2_rev);
    assert_eq!(
        moved.result.as_ref().map(|r| r.revision),
        Some(stored_q2_rev)
    );

    // Steer: stale turn_id fence + promote_item_id deletes queue item and bumps turn_generation.
    let (active_turn, _) = daemon.active_turn(&root_id).expect("root turn");
    let gen_before = daemon
        .active_turn_generation(&root_id)
        .expect("turn generation");
    let stale_steer = missions
        .steer(v1::SteerRequest {
            meta: meta(entity(&root_id), 0),
            turn_id: "wrong-turn".into(),
            method: Some(v1::SteerMethod::SafeRestart as i32),
            message_ref: None,
            promote_item_id: Some(q1_id.clone()),
        })
        .await
        .expect("stale steer")
        .into_inner();
    assert_rejected(&stale_steer, v1::IssueCode::StaleTurn);
    let promoted = missions
        .steer(v1::SteerRequest {
            meta: meta(entity(&root_id), 0),
            turn_id: active_turn,
            method: Some(v1::SteerMethod::SafeRestart as i32),
            message_ref: None,
            promote_item_id: Some(q1_id.clone()),
        })
        .await
        .expect("promote steer")
        .into_inner();
    assert_eq!(phase(&promoted), v1::ReceiptPhase::Accepted);
    assert_eq!(
        daemon.read(|s| {
            s.get::<v1::QueueItem>(&q1_id)
                .and_then(|q| q.claim_id.clone())
        }),
        Some(promoted.client_request_id.clone()),
        "promoted queue item is claimed until an execution adapter confirms delivery"
    );
    struct SmokeExecAdapter;
    impl akort_daemon::AgentRunner for SmokeExecAdapter {
        fn dispatch(
            &self,
            intent: akort_daemon::mission::AgentDispatch,
        ) -> akort_daemon::Io<
            '_,
            Result<akort_daemon::DispatchAck, akort_daemon::mission::DispatchError>,
        > {
            Box::pin(async move {
                Ok(akort_daemon::DispatchAck::new(format!(
                    "ack:{}",
                    intent.intent_key
                )))
            })
        }
    }
    let drain_report = daemon
        .drain_agent_outbox(&SmokeExecAdapter)
        .await
        .expect("drain promoted steer");
    assert_eq!(drain_report.settled, 1);
    assert!(daemon.read(|s| s.get::<v1::QueueItem>(&q1_id).is_none()));
    // The SafeRestart bump now happens in `begin_safe_restart_in_tx` once the old attempt settled.
    assert_eq!(daemon.active_turn_generation(&root_id), Some(gen_before));

    // StopAll with singular "mission" scope kind + RestartAgent (and paused mission GateBlocked).
    let stopped_all = tree
        .stop_all(v1::StopAllRequest {
            meta: meta(local(), 0),
            scope_ref: Some(v1::Ref {
                kind: "mission".into(),
                id: mission_id.clone(),
                ..Default::default()
            }),
        })
        .await
        .expect("stop all singular")
        .into_inner();
    assert_accepted(&stopped_all);
    assert_eq!(stopped_all.revision, 1);

    let mission_rev = daemon
        .read(|s| {
            s.get::<v1::Mission>(&mission_id)
                .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
        })
        .expect("mission rev");
    let paused = tree
        .pause_tree(v1::PauseTreeRequest {
            meta: meta(mission(&mission_id), mission_rev),
        })
        .await
        .expect("pause")
        .into_inner();
    assert_accepted(&paused);
    let restart_blocked = tree
        .restart_agent(v1::RestartAgentRequest {
            meta: meta(entity(&root_id), 0),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
        })
        .await
        .expect("restart paused")
        .into_inner();
    assert_rejected(&restart_blocked, v1::IssueCode::GateBlocked);

    let paused_rev = daemon
        .read(|s| {
            s.get::<v1::Mission>(&mission_id)
                .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
        })
        .expect("paused rev");
    let resumed = tree
        .resume_tree(v1::ResumeTreeRequest {
            meta: meta(mission(&mission_id), paused_rev),
        })
        .await
        .expect("resume")
        .into_inner();
    assert_accepted(&resumed);
    let old_turn = daemon
        .read(|s| s.internal.agents.get(&root_id).map(|m| m.turn_id.clone()))
        .expect("old turn");
    let restarted = tree
        .restart_agent(v1::RestartAgentRequest {
            meta: meta(entity(&root_id), 0),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
        })
        .await
        .expect("restart live")
        .into_inner();
    assert_eq!(phase(&restarted), v1::ReceiptPhase::Accepted);
    let new_turn = daemon
        .read(|s| s.internal.agents.get(&root_id).map(|m| m.turn_id.clone()))
        .expect("new turn");
    assert_ne!(new_turn, old_turn);
    assert!(daemon.read(|s| {
        s.tables.transcript.values().any(|t| {
            t.thread_id == root_agent.thread_id
                && matches!(
                    t.body.as_ref(),
                    Some(v1::transcript_item::Body::Marker(m)) if m.label == "restarted:compact"
                )
        })
    }));

    // SetWatcher by watcher_id AND by linked agent_id syncs Watcher.enabled and Agent.state.
    let disabled_w = tree
        .set_watcher(v1::SetWatcherRequest {
            meta: meta(entity(ids::AGENT_PR_WATCH), 0),
            rule_ref: None,
            action: Some(v1::WatcherAction::Disable as i32),
        })
        .await
        .expect("disable watcher via agent_id")
        .into_inner();
    assert_accepted(&disabled_w);
    assert_eq!(
        daemon.read(|s| s.get::<v1::Watcher>(ids::WATCHER_PRS).map(|w| w.enabled)),
        Some(false)
    );
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::Agent>(ids::AGENT_PR_WATCH)
            .and_then(|a| a.state)),
        Some(v1::AgentState::Stopped as i32)
    );
    let enabled_w = tree
        .set_watcher(v1::SetWatcherRequest {
            meta: meta(entity(ids::WATCHER_PRS), 0),
            rule_ref: None,
            action: Some(v1::WatcherAction::Enable as i32),
        })
        .await
        .expect("enable watcher via watcher_id")
        .into_inner();
    assert_accepted(&enabled_w);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::Agent>(ids::AGENT_PR_WATCH)
            .and_then(|a| a.state)),
        Some(v1::AgentState::Waiting as i32)
    );

    // ListMcpServers + SetMcpServer lifecycle.
    let listed_mcp = routing
        .list_mcp_servers(v1::ListMcpServersRequest {
            window: window(20, ""),
        })
        .await
        .expect("list mcp")
        .into_inner();
    assert_eq!(listed_mcp.rows.len(), 4);
    let disable_mcp = routing
        .set_mcp_server(v1::SetMcpServerRequest {
            meta: meta(entity("github"), 0),
            config_ref: Some(v1::Ref {
                kind: "mcp_config".into(),
                id: "github".into(),
                ..Default::default()
            }),
            action: Some(v1::McpServerAction::Disable as i32),
            config: None,
        })
        .await
        .expect("disable mcp")
        .into_inner();
    assert_accepted(&disable_mcp);
    assert_eq!(
        daemon.read(|s| s.get::<v1::McpServer>("github").and_then(|m| m.state)),
        Some(v1::McpServerState::Disabled as i32)
    );

    // SyncEvents delivers Edge, QuotaWindow, ConnectionRoute, and PullRequest changes.
    let (outbound, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(16);
    let mut inbound = EventStreamServiceClient::with_interceptor(channel.clone(), auth.clone())
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("sync")
        .into_inner();
    for (interest, collection) in [
        ("i-plan", "plan"),
        ("i-routing", "routing"),
        ("i-envs", "environments"),
        ("i-prs", "prs"),
    ] {
        outbound
            .send(v1::ClientFrame {
                frame: Some(Out::Subscribe(v1::SubscribeRequest {
                    interest_id: interest.into(),
                    generation: 1,
                    target: Some(local()),
                    collection: collection.into(),
                    filter: String::new(),
                    after_cursor: None,
                    stream_epoch: Some(daemon.stream_epoch().into()),
                    read_proof: None,
                    gateway_read_proof: None,
                })),
            })
            .await
            .expect("subscribe");
        assert!(matches!(next(&mut inbound).await, In::Ready(_)));
        assert!(matches!(next(&mut inbound).await, In::CaughtUp(_)));
    }

    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: "evt-node-a".into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                ..Default::default()
            },
        )
        .await
        .expect("node a");
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: "evt-node-b".into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                ..Default::default()
            },
        )
        .await
        .expect("node b");
    daemon
        .plan_add_edge("evt-node-a", "evt-node-b")
        .await
        .expect("edge");
    daemon
        .host(|tx| {
            tx.put(v1::QuotaWindow {
                r#ref: Some(tx.make_ref("quotas", "quota-live-5h", 1)),
                account_key: ids::ACCOUNT_NORTH.into(),
                window_key: "five_hour".into(),
                used_fraction: 0.45,
                ..Default::default()
            });
            tx.put(v1::ConnectionRoute {
                r#ref: Some(tx.make_ref("routes", "route-live-test", 1)),
                environment_id: ids::ENV_LOCAL.into(),
                kind: Some(v1::ConnectionRouteKind::Lan as i32),
                address: "grpc://10.0.0.99:50051".into(),
                preferred: false,
                last_ok: None,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("put quota and route");
    let watched = prs
        .watch_pr(v1::WatchPrRequest {
            meta: meta(entity(ids::PR_248), 0),
            enabled: true,
        })
        .await
        .expect("watch pr")
        .into_inner();
    assert_accepted(&watched);

    let (mut saw_edge, mut saw_quota, mut saw_route, mut saw_pr) = (false, false, false, false);
    for _ in 0..32 {
        if saw_edge && saw_quota && saw_route && saw_pr {
            break;
        }
        if let In::Delta(delta) = next(&mut inbound).await {
            match delta.event.and_then(|e| e.change) {
                Some(v1::event::Change::Edge(_)) if delta.interest_id == "i-plan" => {
                    saw_edge = true;
                }
                Some(v1::event::Change::QuotaWindow(_)) if delta.interest_id == "i-routing" => {
                    saw_quota = true;
                }
                Some(v1::event::Change::ConnectionRoute(_)) if delta.interest_id == "i-envs" => {
                    saw_route = true;
                }
                Some(v1::event::Change::PullRequest(_)) if delta.interest_id == "i-prs" => {
                    saw_pr = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_edge, "expected Change::Edge on plan collection");
    assert!(
        saw_quota,
        "expected Change::QuotaWindow on routing collection"
    );
    assert!(
        saw_route,
        "expected Change::ConnectionRoute on environments collection"
    );
    assert!(saw_pr, "expected Change::PullRequest on prs collection");

    drop(outbound);
    drop(inbound);
    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}

#[tokio::test]
async fn steer_and_restart_agent_durable_actions_survive_daemon_restart() {
    use akort_daemon::mission::{
        AgentDispatch, AgentDispatchAction, AgentOutboxPayload, AgentOutboxReport, AgentRunner,
        DispatchAck, DispatchError, OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_STEER, ReconcileOutcome,
    };
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    struct ScriptedRunner {
        dispatches: Arc<Mutex<Vec<AgentDispatch>>>,
        confirmed: Arc<Mutex<BTreeMap<String, DispatchAck>>>,
        fail_promoted_transient: bool,
        fail_restart_transient: bool,
        fail_permanent: bool,
    }

    impl AgentRunner for ScriptedRunner {
        fn dispatch(
            &self,
            intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            let dispatches = self.dispatches.clone();
            let confirmed = self.confirmed.clone();
            let fail_promoted = self.fail_promoted_transient;
            let fail_restart = self.fail_restart_transient;
            let fail_perm = self.fail_permanent;
            Box::pin(async move {
                let intent_key = intent.intent_key.clone();
                let action = intent.action.clone();
                let ack = DispatchAck::new(format!("runtime-ack-{intent_key}"));
                dispatches.lock().expect("lock").push(intent);
                if fail_perm {
                    return Err(DispatchError::Permanent("provider rejected".into()));
                }
                match action {
                    AgentDispatchAction::Steer {
                        promoted_item_id: Some(_),
                        ..
                    } if fail_promoted => {
                        Err(DispatchError::Transient("transient steer timeout".into()))
                    }
                    AgentDispatchAction::RestartAgent { .. } if fail_restart => {
                        Err(DispatchError::Transient("transient restart timeout".into()))
                    }
                    _ => {
                        confirmed
                            .lock()
                            .expect("lock")
                            .insert(intent_key, ack.clone());
                        Ok(ack)
                    }
                }
            })
        }

        fn reconcile(
            &self,
            intent_key: &str,
        ) -> akort_daemon::Io<'_, Result<ReconcileOutcome, DispatchError>> {
            let confirmed = self.confirmed.clone();
            let key = intent_key.to_owned();
            Box::pin(async move {
                if let Some(ack) = confirmed.lock().expect("lock").get(&key).cloned() {
                    Ok(ReconcileOutcome::Confirmed(ack))
                } else {
                    Ok(ReconcileOutcome::NotExecuted)
                }
            })
        }
    }

    async fn lookup_receipt(daemon: &akort_daemon::AkortDaemon, command_id: &str) -> v1::Receipt {
        match daemon
            .get_receipt(
                &owner(),
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: "desktop-local".into(),
                    client_request_id: command_id.to_owned(),
                },
            )
            .await
            .expect("get_receipt")
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    let dir = TestDir::new("durable-steer-restart");
    let daemon = open_seeded(&dir, clock());
    let coord_turn = daemon
        .active_turn(ids::AGENT_COORDINATOR)
        .expect("coordinator turn")
        .0;
    let coord_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(ids::AGENT_COORDINATOR.into()),
        ..Default::default()
    };

    let inline_ref = daemon
        .submit(
            &owner(),
            stage_message(coord_target.clone(), "Inline durable steer payload"),
        )
        .await
        .expect("stage inline")
        .result
        .expect("inline ref");
    let inline_receipt = daemon
        .submit(
            &owner(),
            v1::SteerRequest {
                meta: meta(coord_target.clone(), 0),
                turn_id: coord_turn.clone(),
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(inline_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("inline steer");
    assert_accepted(&inline_receipt);
    assert_eq!(phase(&inline_receipt), v1::ReceiptPhase::Accepted);

    let promoted_body = format!("Promoted durable steer payload: {}", "z".repeat(4600));
    let queued_ref = daemon
        .submit(
            &owner(),
            stage_message(coord_target.clone(), &promoted_body),
        )
        .await
        .expect("stage queued")
        .result
        .expect("queued ref");
    let queued = daemon
        .submit(
            &owner(),
            v1::QueueRequest {
                meta: meta(coord_target.clone(), 0),
                message_ref: Some(queued_ref),
            },
        )
        .await
        .expect("queue item");
    assert_accepted(&queued);
    let queued_id = queued.result.expect("queue ref").id;

    let promote_receipt = daemon
        .submit(
            &owner(),
            v1::SteerRequest {
                meta: meta(coord_target.clone(), 0),
                turn_id: coord_turn.clone(),
                method: Some(v1::SteerMethod::SafeRestart as i32),
                message_ref: None,
                promote_item_id: Some(queued_id.clone()),
            },
        )
        .await
        .expect("promote steer");
    assert_accepted(&promote_receipt);
    assert_eq!(phase(&promote_receipt), v1::ReceiptPhase::Accepted);

    let restart_receipt = daemon
        .submit(
            &owner(),
            v1::RestartAgentRequest {
                meta: meta(entity(ids::AGENT_CLIENT), 0),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
            },
        )
        .await
        .expect("restart agent");
    assert_accepted(&restart_receipt);
    assert_eq!(phase(&restart_receipt), v1::ReceiptPhase::Accepted);

    assert_eq!(
        daemon.read(|s| {
            s.get::<v1::QueueItem>(&queued_id)
                .and_then(|q| q.claim_id.clone())
        }),
        Some(promote_receipt.client_request_id.clone()),
        "promoted queue item remains claimed until runtime confirms delivery"
    );

    let outbox_rows: Vec<(String, String, String, Vec<u8>)> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT intent_key, kind, state, payload FROM outbox
                 WHERE kind IN (?1, ?2) ORDER BY created_cursor ASC, intent_key ASC",
            )?;
            let rows = stmt.query_map([OUTBOX_KIND_STEER, OUTBOX_KIND_RESTART_AGENT], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("read outbox rows");
    assert_eq!(outbox_rows.len(), 3);
    assert!(
        outbox_rows
            .iter()
            .all(|(_, _, state, _)| state == "pending")
    );
    let promoted_outbox_payload: AgentOutboxPayload =
        serde_json::from_slice(&outbox_rows[1].3).expect("decode promoted outbox payload");
    assert!(matches!(
        promoted_outbox_payload,
        AgentOutboxPayload::Steer {
            ref payload_text,
            ref promoted_item_id,
            ..
        } if payload_text == &promoted_body && promoted_item_id.as_deref() == Some(queued_id.as_str())
    ));

    // Pass 1: inline steer succeeds; promoted steer and restart fail transiently.
    let pass1_log = Arc::new(Mutex::new(Vec::new()));
    let pass1_confirmed = Arc::new(Mutex::new(BTreeMap::new()));
    let pass1_runner = ScriptedRunner {
        dispatches: pass1_log.clone(),
        confirmed: pass1_confirmed.clone(),
        fail_promoted_transient: true,
        fail_restart_transient: true,
        fail_permanent: false,
    };
    let report1 = daemon
        .drain_agent_outbox(&pass1_runner)
        .await
        .expect("drain pass 1");
    // SafeRestart no longer moves the generation at enqueue, so the earlier inline steer still targets the live turn.
    assert_eq!(
        report1,
        AgentOutboxReport {
            claimed: 3,
            settled: 1,
            retryable: 2,
            failed: 0,
            retried: 0,
            uncertain: 0,
        }
    );
    assert_eq!(
        daemon.read(|s| {
            s.get::<v1::QueueItem>(&queued_id)
                .and_then(|q| q.claim_id.clone())
        }),
        Some(promote_receipt.client_request_id.clone()),
        "transient failure keeps promoted queue item claimed rather than dropping it"
    );
    let inline_settled = lookup_receipt(&daemon, &inline_receipt.client_request_id).await;
    assert_eq!(phase(&inline_settled), v1::ReceiptPhase::Completed);
    assert_eq!(
        phase(&lookup_receipt(&daemon, &promote_receipt.client_request_id).await),
        v1::ReceiptPhase::Accepted
    );
    assert_eq!(
        phase(&lookup_receipt(&daemon, &restart_receipt.client_request_id).await),
        v1::ReceiptPhase::Accepted
    );

    // Simulate a crash leaving restart_agent in 'claimed' before daemon shutdown.
    let restart_key = outbox_rows[2].0.clone();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'claimed' WHERE intent_key = ?1",
                    [restart_key],
                )
                .expect("simulate mid-claim crash");
            Ok(())
        })
        .await
        .expect("host")
        .expect("mark claimed");

    shutdown(daemon);

    // Reopen daemon: claimed rows stay 'claimed' until the runner reconciles by intent_key (no blind reset).
    let reopened = open_plain(&dir, ids::ENV_LOCAL, clock());
    assert_eq!(
        reopened.read(|s| {
            s.get::<v1::QueueItem>(&queued_id)
                .and_then(|q| q.claim_id.clone())
        }),
        Some(promote_receipt.client_request_id.clone())
    );
    let (pending_after_restart, claimed_after_restart): (i64, i64) = reopened
        .query_ledger(|conn| {
            let pending: i64 = conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind IN (?1, ?2) AND state = 'pending'",
                [OUTBOX_KIND_STEER, OUTBOX_KIND_RESTART_AGENT],
                |r| r.get(0),
            )?;
            let claimed: i64 = conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind IN (?1, ?2) AND state = 'claimed'",
                [OUTBOX_KIND_STEER, OUTBOX_KIND_RESTART_AGENT],
                |r| r.get(0),
            )?;
            Ok((pending, claimed))
        })
        .await
        .expect("count pending/claimed after restart");
    assert_eq!(pending_after_restart, 1);
    assert_eq!(claimed_after_restart, 1);

    // Pass 2 after restart: reconcile proves the restart NotExecuted, so T10 finishes it and enqueues its one `:r1`
    // retry; the promoted steer re-claims at generation 2 and the fresh `:r1` row claims at generation 1.
    let pass2_log = Arc::new(Mutex::new(Vec::new()));
    let pass2_runner = ScriptedRunner {
        dispatches: pass2_log.clone(),
        confirmed: pass1_confirmed.clone(),
        fail_promoted_transient: false,
        fail_restart_transient: false,
        fail_permanent: false,
    };
    let report2 = reopened
        .drain_agent_outbox(&pass2_runner)
        .await
        .expect("drain pass 2");
    assert_eq!(
        report2,
        AgentOutboxReport {
            claimed: 2,
            settled: 2,
            retryable: 0,
            failed: 0,
            retried: 1,
            uncertain: 0,
        }
    );
    assert!(
        reopened.read(|s| s.get::<v1::QueueItem>(&queued_id).is_none()),
        "promoted queue item removed once runtime confirms delivery"
    );
    let retried = pass2_log.lock().expect("lock").clone();
    assert_eq!(retried.len(), 2);
    assert_eq!(retried[0].claim_generation, 2);
    assert_eq!(
        retried[0].action,
        AgentDispatchAction::Steer {
            method: v1::SteerMethod::SafeRestart,
            payload_text: promoted_body,
            promoted_item_id: Some(queued_id),
        }
    );
    assert_eq!(
        retried[1].intent_key,
        akort_daemon::harness::restart::retry_key(&outbox_rows[2].0)
    );
    assert_eq!(retried[1].claim_generation, 1);
    assert_eq!(
        retried[1].action,
        AgentDispatchAction::RestartAgent {
            context_policy: v1::ContextPolicy::Compact,
        }
    );
    assert_eq!(
        phase(&lookup_receipt(&reopened, &promote_receipt.client_request_id).await),
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        phase(&lookup_receipt(&reopened, &restart_receipt.client_request_id).await),
        v1::ReceiptPhase::Completed
    );
    let done_count: i64 = reopened
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind IN (?1, ?2) AND state = 'done'",
                [OUTBOX_KIND_STEER, OUTBOX_KIND_RESTART_AGENT],
                |r| r.get(0),
            )?)
        })
        .await
        .expect("count done");
    assert_eq!(
        done_count, 4,
        "both steers, the restart and its `:r1` retry"
    );

    // Pass 3 is a no-op once every intent settled.
    let report3 = reopened
        .drain_agent_outbox(&pass2_runner)
        .await
        .expect("drain pass 3");
    assert_eq!(report3, AgentOutboxReport::default());

    // Permanent dispatch failure marks outbox done, settles receipt Failed(ProviderFailure),
    // and restores a promoted queue item's original rank (claim_id cleared).
    let perm_q_ref = reopened
        .submit(
            &owner(),
            stage_message(coord_target.clone(), "Restore me on permanent failure"),
        )
        .await
        .expect("stage restore queue")
        .result
        .expect("restore ref");
    let perm_q = reopened
        .submit(
            &owner(),
            v1::QueueRequest {
                meta: meta(coord_target.clone(), 0),
                message_ref: Some(perm_q_ref),
            },
        )
        .await
        .expect("queue restore item");
    let perm_q_id = perm_q.result.expect("queue ref").id;
    let orig_order_key = reopened
        .read(|s| {
            s.get::<v1::QueueItem>(&perm_q_id)
                .map(|q| q.order_key.clone())
        })
        .expect("orig order_key");
    let coord_turn_now = reopened
        .active_turn(ids::AGENT_COORDINATOR)
        .expect("turn now")
        .0;
    let perm_promote_receipt = reopened
        .submit(
            &owner(),
            v1::SteerRequest {
                meta: meta(coord_target.clone(), 0),
                turn_id: coord_turn_now,
                method: Some(v1::SteerMethod::SafeRestart as i32),
                message_ref: None,
                promote_item_id: Some(perm_q_id.clone()),
            },
        )
        .await
        .expect("promote for permanent failure");
    assert_eq!(phase(&perm_promote_receipt), v1::ReceiptPhase::Accepted);
    let perm_receipt = reopened
        .submit(
            &owner(),
            v1::RestartAgentRequest {
                meta: meta(entity(ids::AGENT_CLIENT), 0),
                context_policy: Some(v1::ContextPolicy::Fresh as i32),
            },
        )
        .await
        .expect("restart for permanent failure");
    assert_eq!(phase(&perm_receipt), v1::ReceiptPhase::Accepted);
    let perm_runner = ScriptedRunner {
        dispatches: Arc::new(Mutex::new(Vec::new())),
        confirmed: Arc::new(Mutex::new(BTreeMap::new())),
        fail_promoted_transient: false,
        fail_restart_transient: false,
        fail_permanent: true,
    };
    let perm_report = reopened
        .drain_agent_outbox(&perm_runner)
        .await
        .expect("drain permanent");
    assert_eq!(
        perm_report,
        AgentOutboxReport {
            claimed: 2,
            settled: 0,
            retryable: 0,
            failed: 2,
            retried: 0,
            uncertain: 0,
        }
    );
    let failed_receipt = lookup_receipt(&reopened, &perm_receipt.client_request_id).await;
    assert_eq!(phase(&failed_receipt), v1::ReceiptPhase::Failed);
    assert_eq!(
        failed_receipt.client_request_id,
        perm_receipt.client_request_id
    );
    let failed_issue = failed_receipt.issue.expect("failed receipt carries issue");
    assert_eq!(
        failed_issue.code,
        Some(v1::IssueCode::ProviderFailure as i32)
    );
    assert_eq!(
        failed_issue
            .provider
            .as_ref()
            .map(|p| p.reason_code.as_str()),
        Some("provider rejected"),
        "issue detail must carry the runner's permanent-failure reason"
    );
    let failed_promote = lookup_receipt(&reopened, &perm_promote_receipt.client_request_id).await;
    assert_eq!(phase(&failed_promote), v1::ReceiptPhase::Failed);
    let restored_q = reopened
        .read(|s| s.get::<v1::QueueItem>(&perm_q_id).cloned())
        .expect("promoted queue item restored after permanent failure");
    assert_eq!(restored_q.claim_id, None);
    assert_eq!(restored_q.order_key, orig_order_key);

    // Reconciliation of an already-executed 'claimed' intent settles Completed with zero duplicate dispatch.
    let dedup_receipt = reopened
        .submit(
            &owner(),
            v1::RestartAgentRequest {
                meta: meta(entity(ids::AGENT_CLIENT), 0),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("restart for reconcile dedup");
    let dedup_key = akort_daemon::mission::restart_intent_key(
        ids::AGENT_CLIENT,
        &owner().principal,
        &owner().device,
        &dedup_receipt.client_request_id,
    );
    let dedup_key_sql = dedup_key.clone();
    reopened
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                    [dedup_key_sql],
                )
                .expect("simulate crash after runtime execution");
            Ok(())
        })
        .await
        .expect("host")
        .expect("mark claimed");
    let dedup_dispatches = Arc::new(Mutex::new(Vec::new()));
    let dedup_confirmed = Arc::new(Mutex::new(BTreeMap::from([(
        dedup_key,
        DispatchAck::new("already-ran-ack"),
    )])));
    let dedup_runner = ScriptedRunner {
        dispatches: dedup_dispatches.clone(),
        confirmed: dedup_confirmed,
        fail_promoted_transient: false,
        fail_restart_transient: false,
        fail_permanent: false,
    };
    let dedup_report = reopened
        .drain_agent_outbox(&dedup_runner)
        .await
        .expect("drain dedup");
    assert_eq!(
        dedup_report,
        AgentOutboxReport {
            claimed: 0,
            settled: 1,
            retryable: 0,
            failed: 0,
            retried: 0,
            uncertain: 0,
        }
    );
    assert!(
        dedup_dispatches.lock().expect("lock").is_empty(),
        "already-executed intent must reconcile without double-dispatch"
    );
    assert_eq!(
        phase(&lookup_receipt(&reopened, &dedup_receipt.client_request_id).await),
        v1::ReceiptPhase::Completed
    );

    // Uncertain claim reconciliation fences the claimed intent durably (zero SQLite CHECK failure,
    // survives daemon restart, never re-dispatched) while later pending intents still drain cleanly.
    let uncertain_receipt = reopened
        .submit(
            &owner(),
            v1::RestartAgentRequest {
                meta: meta(entity(ids::AGENT_CLIENT), 0),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
            },
        )
        .await
        .expect("restart for uncertain reconciliation");
    let uncertain_key = akort_daemon::mission::restart_intent_key(
        ids::AGENT_CLIENT,
        &owner().principal,
        &owner().device,
        &uncertain_receipt.client_request_id,
    );
    let uncertain_key_sql = uncertain_key.clone();
    reopened
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                    [uncertain_key_sql],
                )
                .expect("simulate uncertain claimed row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("mark uncertain claimed");
    let later_pending = reopened
        .submit(
            &owner(),
            v1::RestartAgentRequest {
                meta: meta(entity(ids::AGENT_CLIENT), 0),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("later pending restart");
    struct UncertainFirstRunner {
        uncertain_key: String,
        dispatches: Arc<Mutex<Vec<AgentDispatch>>>,
    }
    impl AgentRunner for UncertainFirstRunner {
        fn dispatch(
            &self,
            intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            let dispatches = self.dispatches.clone();
            Box::pin(async move {
                let ack = DispatchAck::new(format!("after-uncertain:{}", intent.intent_key));
                dispatches.lock().expect("lock").push(intent);
                Ok(ack)
            })
        }
        fn reconcile(
            &self,
            intent_key: &str,
        ) -> akort_daemon::Io<'_, Result<ReconcileOutcome, DispatchError>> {
            let is_uncertain = intent_key == self.uncertain_key;
            Box::pin(async move {
                if is_uncertain {
                    Ok(ReconcileOutcome::Uncertain(
                        "provider session outcome unknowable".into(),
                    ))
                } else {
                    Ok(ReconcileOutcome::NotExecuted)
                }
            })
        }
    }
    let after_uncertain_log = Arc::new(Mutex::new(Vec::new()));
    let uncertain_runner = UncertainFirstRunner {
        uncertain_key: uncertain_key.clone(),
        dispatches: after_uncertain_log.clone(),
    };
    let uncertain_report = reopened
        .drain_agent_outbox(&uncertain_runner)
        .await
        .expect("uncertain claim must not fail SQLite CHECK or stall later pending jobs");
    assert_eq!(
        uncertain_report,
        AgentOutboxReport {
            claimed: 1,
            settled: 1,
            retryable: 0,
            failed: 0,
            retried: 0,
            uncertain: 1,
        }
    );
    assert_eq!(
        reopened
            .uncertain_outbox_intents()
            .get(&uncertain_key)
            .map(String::as_str),
        Some("provider session outcome unknowable")
    );
    assert_eq!(
        phase(&lookup_receipt(&reopened, &uncertain_receipt.client_request_id).await),
        v1::ReceiptPhase::Accepted,
        "fenced uncertain intent must not falsely complete or fail"
    );
    assert_eq!(
        phase(&lookup_receipt(&reopened, &later_pending.client_request_id).await),
        v1::ReceiptPhase::Completed,
        "later pending intent must still dispatch and settle cleanly"
    );
    assert_eq!(after_uncertain_log.lock().expect("lock").len(), 1);

    // Restarting preserves the uncertain fence and never re-dispatches the fenced intent.
    shutdown(reopened);
    let reopened2 = open_plain(&dir, ids::ENV_LOCAL, clock());
    assert_eq!(
        reopened2
            .uncertain_outbox_intents()
            .get(&uncertain_key)
            .map(String::as_str),
        Some("provider session outcome unknowable")
    );
    let post_restart_report = reopened2
        .drain_agent_outbox(&uncertain_runner)
        .await
        .expect("drain after restart");
    assert_eq!(post_restart_report, AgentOutboxReport::default());
    assert_eq!(after_uncertain_log.lock().expect("lock").len(), 1);
    shutdown(reopened2);
}

#[tokio::test]
async fn uncertain_fenced_intent_is_listed_as_mission_blocker_across_two_restarts() {
    use akort_daemon::mission::{
        AgentDispatch, AgentRunner, DispatchAck, DispatchError, ReconcileOutcome,
    };
    use std::sync::Arc;

    struct UncertainRunner;
    impl AgentRunner for UncertainRunner {
        fn dispatch(
            &self,
            _intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async { Err(DispatchError::Permanent("must not dispatch".into())) })
        }
        fn reconcile(
            &self,
            _intent_key: &str,
        ) -> akort_daemon::Io<'_, Result<ReconcileOutcome, DispatchError>> {
            Box::pin(async {
                Ok(ReconcileOutcome::Uncertain(
                    "provider session outcome unknowable".into(),
                ))
            })
        }
    }

    async fn mission_fenced_blockers(daemon: &Arc<akort_daemon::AkortDaemon>) -> Vec<v1::Blocker> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(akort_daemon::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        let rows = MissionServiceClient::with_interceptor(channel, owner_auth(daemon))
            .list_blockers(v1::ListBlockersRequest {
                window: Some(v1::Window {
                    target: Some(mission(ids::MISSION_LIVE)),
                    page: Some(v1::PageRequest {
                        page_size: 10,
                        page_token: String::new(),
                    }),
                    ..Default::default()
                }),
                blockers: Some(v1::Ref {
                    kind: "mission_fenced".into(),
                    id: ids::MISSION_LIVE.into(),
                    ..Default::default()
                }),
            })
            .await
            .expect("list_blockers")
            .into_inner()
            .rows;
        let _ = stop.send(());
        server.await.expect("join server").expect("serve");
        rows
    }

    fn assert_fenced_blocker(rows: &[v1::Blocker], intent_key: &str, when: &str) {
        let matching: Vec<_> = rows
            .iter()
            .filter(|b| b.r#ref.as_ref().is_some_and(|r| r.id == intent_key))
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "{when}: fenced intent must be listed once, got {rows:?}"
        );
        assert_eq!(matching[0].reason_code, "uncertain_fenced", "{when}");
    }

    let dir = TestDir::new("grpc-fenced-blockers");
    let daemon = open_seeded(&dir, clock());
    let receipt = daemon
        .submit(
            &owner(),
            v1::RestartAgentRequest {
                meta: meta(entity(ids::AGENT_CLIENT), 0),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
            },
        )
        .await
        .expect("restart for uncertain fence");
    let intent_key = akort_daemon::mission::restart_intent_key(
        ids::AGENT_CLIENT,
        &owner().principal,
        &owner().device,
        &receipt.client_request_id,
    );
    let claimed_key = intent_key.clone();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                    [claimed_key],
                )
                .expect("simulate uncertain claimed row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("mark claimed");
    daemon
        .drain_agent_outbox(&UncertainRunner)
        .await
        .expect("drain fences uncertain claim");
    assert!(daemon.uncertain_outbox_intents().contains_key(&intent_key));
    shutdown(daemon);

    let reopened = open_plain(&dir, ids::ENV_LOCAL, clock());
    assert_fenced_blocker(
        &mission_fenced_blockers(&reopened).await,
        &intent_key,
        "after first restart",
    );
    shutdown(reopened);

    let reopened2 = open_plain(&dir, ids::ENV_LOCAL, clock());
    assert_fenced_blocker(
        &mission_fenced_blockers(&reopened2).await,
        &intent_key,
        "after second restart",
    );
    shutdown(reopened2);

    let reopened3 = open_plain(&dir, ids::ENV_LOCAL, clock());
    assert_fenced_blocker(
        &mission_fenced_blockers(&reopened3).await,
        &intent_key,
        "after third restart",
    );
    shutdown(reopened3);
}

#[tokio::test]
async fn background_outbox_worker_settles_grpc_steer_and_restart_without_manual_drain() {
    use akort_daemon::mission::{
        AgentDispatch, AgentDispatchAction, AgentRunner, DispatchAck, DispatchError,
        OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_STEER, ReconcileOutcome,
    };
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    async fn wait_for_completed_receipts(
        inbound: &mut tonic::Streaming<v1::ServerFrame>,
        expected: &[String],
    ) {
        let mut remaining: BTreeSet<String> = expected.iter().cloned().collect();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !remaining.is_empty() {
                if let In::Delta(delta) = next(inbound).await
                    && let Some(v1::event::Change::Receipt(receipt)) =
                        delta.event.and_then(|e| e.change)
                    && receipt.phase == Some(v1::ReceiptPhase::Completed as i32)
                {
                    remaining.remove(&receipt.client_request_id);
                }
            }
        })
        .await
        .expect("background outbox worker settles receipts within deadline");
    }

    async fn grpc_get_receipt(
        missions: &mut MissionServiceClient<AuthedChannel>,
        command_id: &str,
    ) -> v1::Receipt {
        match missions
            .get_receipt(v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: "desktop-local".into(),
                client_request_id: command_id.to_owned(),
            })
            .await
            .expect("get_receipt")
            .into_inner()
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    // Part 1: live gRPC server auto-starts InProcessAgentRuntime (same runner wired into akortd)
    // and enforces exclusive single-worker ownership.
    struct RecordingAckRunner {
        dispatches: Arc<Mutex<Vec<AgentDispatch>>>,
        empty_ack: bool,
    }

    impl AgentRunner for RecordingAckRunner {
        fn dispatch(
            &self,
            intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            let dispatches = self.dispatches.clone();
            let empty_ack = self.empty_ack;
            Box::pin(async move {
                let ack = if empty_ack {
                    DispatchAck::new("   ")
                } else {
                    DispatchAck::new(format!(
                        "runtime-ack-{}-{}",
                        intent.intent_key, intent.claim_generation
                    ))
                };
                dispatches.lock().expect("lock").push(intent);
                Ok(ack)
            })
        }

        fn reconcile(
            &self,
            _intent_key: &str,
        ) -> akort_daemon::Io<'_, Result<ReconcileOutcome, DispatchError>> {
            Box::pin(async { Ok(ReconcileOutcome::NotExecuted) })
        }
    }

    let dir = TestDir::new("grpc-live-outbox-worker");
    let live_dispatches = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(RecordingAckRunner {
        dispatches: live_dispatches.clone(),
        empty_ack: false,
    });
    let daemon = akort_daemon::AkortDaemon::open(
        akort_daemon::DaemonConfig::new(dir.path())
            .with_clock(clock())
            .with_atlas_seed()
            .with_agent_runner(adapter.clone()),
    )
    .expect("open daemon with configured execution adapter");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");

    let auth = owner_auth(&daemon);
    let mut missions = MissionServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut tree = TreeServiceClient::with_interceptor(channel.clone(), auth.clone());
    let (outbound, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(16);
    let mut inbound = EventStreamServiceClient::with_interceptor(channel.clone(), auth.clone())
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("sync")
        .into_inner();
    outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Subscribe(v1::SubscribeRequest {
                interest_id: "live-receipts".into(),
                generation: 1,
                target: Some(local()),
                collection: "receipts".into(),
                filter: String::new(),
                after_cursor: None,
                stream_epoch: Some(daemon.stream_epoch().into()),
                read_proof: None,
                gateway_read_proof: None,
            })),
        })
        .await
        .expect("subscribe receipts");
    assert!(matches!(next(&mut inbound).await, In::Ready(_)));
    assert!(matches!(next(&mut inbound).await, In::CaughtUp(_)));

    let coord_turn = daemon
        .active_turn(ids::AGENT_COORDINATOR)
        .expect("coordinator turn")
        .0;
    let coord_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(ids::AGENT_COORDINATOR.into()),
        ..Default::default()
    };
    let staged = missions
        .stage_batch(stage_message(
            coord_target.clone(),
            "Background-drained promoted steer payload",
        ))
        .await
        .expect("stage message")
        .into_inner();
    let queued = missions
        .queue(v1::QueueRequest {
            meta: meta(coord_target.clone(), 0),
            message_ref: staged.result,
        })
        .await
        .expect("queue")
        .into_inner();
    let queued_id = queued.result.expect("queue ref").id;

    let steer_receipt = missions
        .steer(v1::SteerRequest {
            meta: meta(coord_target.clone(), 0),
            turn_id: coord_turn,
            method: Some(v1::SteerMethod::SafeRestart as i32),
            message_ref: None,
            promote_item_id: Some(queued_id.clone()),
        })
        .await
        .expect("steer")
        .into_inner();
    assert_eq!(phase(&steer_receipt), v1::ReceiptPhase::Accepted);

    let restart_receipt = tree
        .restart_agent(v1::RestartAgentRequest {
            meta: meta(entity(ids::AGENT_CLIENT), 0),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
        })
        .await
        .expect("restart_agent")
        .into_inner();
    assert_eq!(phase(&restart_receipt), v1::ReceiptPhase::Accepted);

    wait_for_completed_receipts(
        &mut inbound,
        &[
            steer_receipt.client_request_id.clone(),
            restart_receipt.client_request_id.clone(),
        ],
    )
    .await;

    let settled_steer = grpc_get_receipt(&mut missions, &steer_receipt.client_request_id).await;
    assert_eq!(phase(&settled_steer), v1::ReceiptPhase::Completed);
    let settled_restart = grpc_get_receipt(&mut missions, &restart_receipt.client_request_id).await;
    assert_eq!(phase(&settled_restart), v1::ReceiptPhase::Completed);
    assert!(daemon.read(|s| s.get::<v1::QueueItem>(&queued_id).is_none()));
    let done_count: i64 = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind IN (?1, ?2) AND state = 'done'",
                [OUTBOX_KIND_STEER, OUTBOX_KIND_RESTART_AGENT],
                |r| r.get(0),
            )?)
        })
        .await
        .expect("count done outbox");
    assert_eq!(done_count, 2);
    // Exclusive worker ownership applies to BOTH spawn_agent_outbox_worker AND public drain_agent_outbox.
    assert!(
        daemon.spawn_agent_outbox_worker(adapter.clone()).is_none(),
        "second concurrent outbox worker must be rejected"
    );
    let overlap_err = daemon
        .drain_agent_outbox(adapter.as_ref())
        .await
        .expect_err("direct drain_agent_outbox must reject overlap with active worker");
    assert_eq!(overlap_err.code(), tonic::Code::FailedPrecondition);

    let recorded_live = live_dispatches.lock().expect("lock").clone();
    assert_eq!(recorded_live.len(), 2);
    assert!(recorded_live.iter().any(|d| matches!(
        &d.action,
        AgentDispatchAction::Steer { payload_text, promoted_item_id, .. }
            if payload_text == "Background-drained promoted steer payload"
                && promoted_item_id.as_deref() == Some(queued_id.as_str())
    )));
    assert!(recorded_live.iter().any(|d| matches!(
        &d.action,
        AgentDispatchAction::RestartAgent { context_policy }
            if *context_policy == v1::ContextPolicy::Compact
    )));

    drop(outbound);
    drop(inbound);
    let _ = stop.send(());
    server.await.expect("join server").expect("serve ok");
    shutdown(daemon);

    // Part 1b: unattached daemon keeps Steer durably pending (never rubber-stamps Completed),
    // and an empty runtime ack fails permanently instead of settling Completed.
    let dir_unattached = TestDir::new("grpc-unattached-outbox");
    let unattached = open_seeded(&dir_unattached, clock());
    let u_turn = unattached
        .active_turn(ids::AGENT_COORDINATOR)
        .expect("turn")
        .0;
    let u_staged = unattached
        .submit(
            &owner(),
            stage_message(coord_target.clone(), "Pending until runtime attaches"),
        )
        .await
        .expect("stage")
        .result
        .expect("ref");
    let u_steer = unattached
        .submit(
            &owner(),
            v1::SteerRequest {
                meta: meta(coord_target.clone(), 0),
                turn_id: u_turn,
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(u_staged),
                promote_item_id: None,
            },
        )
        .await
        .expect("unattached steer");
    assert_eq!(phase(&u_steer), v1::ReceiptPhase::Accepted);
    let pending_count: i64 = unattached
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind = ?1 AND state = 'pending'",
                [OUTBOX_KIND_STEER],
                |r| r.get(0),
            )?)
        })
        .await
        .expect("pending count");
    assert_eq!(pending_count, 1);
    let empty_ack_runner = RecordingAckRunner {
        dispatches: Arc::new(Mutex::new(Vec::new())),
        empty_ack: true,
    };
    let empty_report = unattached
        .drain_agent_outbox(&empty_ack_runner)
        .await
        .expect("drain empty ack");
    assert_eq!(empty_report.settled, 0);
    assert_eq!(empty_report.failed, 1);
    let failed_receipt = match unattached
        .get_receipt(
            &owner(),
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: "desktop-local".into(),
                client_request_id: u_steer.client_request_id.clone(),
            },
        )
        .await
        .expect("receipt")
        .lookup
    {
        Some(v1::receipt_lookup::Lookup::Receipt(r)) => r,
        other => panic!("expected failed receipt, got {other:?}"),
    };
    assert_eq!(phase(&failed_receipt), v1::ReceiptPhase::Failed);
    shutdown(unattached);

    // Part 2: crash-reclaimed startup drain + transient backoff retry + notify wake + clean shutdown.
    struct FlakyOnceRunner {
        dispatches: Arc<Mutex<Vec<AgentDispatch>>>,
        fail_first_steer: std::sync::atomic::AtomicBool,
    }

    impl AgentRunner for FlakyOnceRunner {
        fn dispatch(
            &self,
            intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            let dispatches = self.dispatches.clone();
            let should_fail = matches!(intent.action, AgentDispatchAction::Steer { .. })
                && self
                    .fail_first_steer
                    .swap(false, std::sync::atomic::Ordering::AcqRel);
            Box::pin(async move {
                let ack = DispatchAck::new(format!(
                    "flaky-ack-{}-{}",
                    intent.intent_key, intent.claim_generation
                ));
                dispatches.lock().expect("lock").push(intent);
                if should_fail {
                    Err(DispatchError::Transient("retry me".into()))
                } else {
                    Ok(ack)
                }
            })
        }

        fn reconcile(
            &self,
            _intent_key: &str,
        ) -> akort_daemon::Io<'_, Result<ReconcileOutcome, DispatchError>> {
            Box::pin(async { Ok(ReconcileOutcome::NotExecuted) })
        }
    }

    let dir2 = TestDir::new("grpc-worker-retry-shutdown");
    let pre_crash = open_seeded(&dir2, clock());
    let turn = pre_crash
        .active_turn(ids::AGENT_COORDINATOR)
        .expect("turn")
        .0;
    let staged_ref = pre_crash
        .submit(
            &owner(),
            stage_message(coord_target.clone(), "Reclaimed steer across crash"),
        )
        .await
        .expect("stage")
        .result
        .expect("staged ref");
    let reclaimed_steer = pre_crash
        .submit(
            &owner(),
            v1::SteerRequest {
                meta: meta(coord_target, 0),
                turn_id: turn,
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(staged_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("pre-crash steer");
    assert_eq!(phase(&reclaimed_steer), v1::ReceiptPhase::Accepted);
    pre_crash
        .host(|tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'claimed' WHERE kind = ?1",
                    [OUTBOX_KIND_STEER],
                )
                .expect("simulate crash while claimed");
            Ok(())
        })
        .await
        .expect("host")
        .expect("mark claimed");
    shutdown(pre_crash);

    let reopened = open_plain(&dir2, ids::ENV_LOCAL, clock());
    let dispatches = Arc::new(Mutex::new(Vec::new()));
    let worker = reopened
        .spawn_agent_outbox_worker(Arc::new(FlakyOnceRunner {
            dispatches: dispatches.clone(),
            fail_first_steer: std::sync::atomic::AtomicBool::new(true),
        }))
        .expect("first worker acquires exclusive slot");
    assert!(
        reopened
            .spawn_agent_outbox_worker(Arc::new(RecordingAckRunner {
                dispatches: Arc::new(Mutex::new(Vec::new())),
                empty_ack: false,
            }))
            .is_none(),
        "second worker spawn rejected while first worker is active"
    );

    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind 2");
    let addr2 = listener2.local_addr().expect("addr 2");
    let (stop2, stopped2) = tokio::sync::oneshot::channel::<()>();
    let server2 = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener2,
        reopened.clone(),
        async {
            let _ = stopped2.await;
        },
    ));
    let channel2 = tonic::transport::Endpoint::from_shared(format!("http://{addr2}"))
        .expect("endpoint 2")
        .connect()
        .await
        .expect("connect 2");
    let auth2 = owner_auth(&reopened);
    let mut missions2 = MissionServiceClient::with_interceptor(channel2.clone(), auth2.clone());
    let mut tree2 = TreeServiceClient::with_interceptor(channel2.clone(), auth2.clone());
    let (outbound2, rx2) = tokio::sync::mpsc::channel::<v1::ClientFrame>(16);
    let mut inbound2 = EventStreamServiceClient::with_interceptor(channel2.clone(), auth2.clone())
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx2))
        .await
        .expect("sync 2")
        .into_inner();
    outbound2
        .send(v1::ClientFrame {
            frame: Some(Out::Subscribe(v1::SubscribeRequest {
                interest_id: "reclaimed-receipts".into(),
                generation: 1,
                target: Some(local()),
                collection: "receipts".into(),
                filter: String::new(),
                after_cursor: Some(0),
                stream_epoch: Some(reopened.stream_epoch().into()),
                read_proof: None,
                gateway_read_proof: None,
            })),
        })
        .await
        .expect("subscribe 2");
    assert!(matches!(next(&mut inbound2).await, In::Ready(_)));

    wait_for_completed_receipts(
        &mut inbound2,
        std::slice::from_ref(&reclaimed_steer.client_request_id),
    )
    .await;
    let settled_reclaimed =
        grpc_get_receipt(&mut missions2, &reclaimed_steer.client_request_id).await;
    assert_eq!(phase(&settled_reclaimed), v1::ReceiptPhase::Completed);

    let live_restart = tree2
        .restart_agent(v1::RestartAgentRequest {
            meta: meta(entity(ids::AGENT_CLIENT), 0),
            context_policy: Some(v1::ContextPolicy::Fresh as i32),
        })
        .await
        .expect("live restart")
        .into_inner();
    assert_eq!(phase(&live_restart), v1::ReceiptPhase::Accepted);
    wait_for_completed_receipts(
        &mut inbound2,
        std::slice::from_ref(&live_restart.client_request_id),
    )
    .await;
    let settled_live_restart =
        grpc_get_receipt(&mut missions2, &live_restart.client_request_id).await;
    assert_eq!(phase(&settled_live_restart), v1::ReceiptPhase::Completed);

    let recorded = dispatches.lock().expect("lock").clone();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].claim_generation, 1);
    assert_eq!(recorded[1].claim_generation, 2);
    assert_eq!(recorded[2].claim_generation, 1);

    drop(outbound2);
    drop(inbound2);
    let _ = stop2.send(());
    server2.await.expect("join server 2").expect("serve 2 ok");
    reopened.shutdown();
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("worker exits promptly on shutdown")
        .expect("worker task ok");

    // Part 3: direct drain_agent_outbox holds exclusive ownership across overlapping direct drain & worker spawn.
    let dir_excl = TestDir::new("grpc-direct-drain-exclusivity");
    let excl = open_seeded(&dir_excl, clock());
    let _excl_restart = excl
        .submit(
            &owner(),
            v1::RestartAgentRequest {
                meta: meta(entity(ids::AGENT_CLIENT), 0),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
            },
        )
        .await
        .expect("submit restart for exclusivity");
    struct BarrierRunner {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl AgentRunner for BarrierRunner {
        fn dispatch(
            &self,
            intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            let entered = self.entered.clone();
            let release = self.release.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(DispatchAck::new(format!("barrier:{}", intent.intent_key)))
            })
        }
        fn reconcile(
            &self,
            _intent_key: &str,
        ) -> akort_daemon::Io<'_, Result<ReconcileOutcome, DispatchError>> {
            Box::pin(async { Ok(ReconcileOutcome::NotExecuted) })
        }
    }
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let barrier_runner = Arc::new(BarrierRunner {
        entered: entered.clone(),
        release: release.clone(),
    });
    let excl_bg = excl.clone();
    let runner_bg = barrier_runner.clone();
    let active_drain =
        tokio::spawn(async move { excl_bg.drain_agent_outbox(runner_bg.as_ref()).await });
    entered.notified().await;
    // While active_drain is mid-dispatch, both a second direct drain and worker spawn are rejected.
    let second_drain_err = excl
        .drain_agent_outbox(barrier_runner.as_ref())
        .await
        .expect_err("overlapping direct drain must be rejected");
    assert_eq!(second_drain_err.code(), tonic::Code::FailedPrecondition);
    assert!(
        excl.spawn_agent_outbox_worker(barrier_runner.clone())
            .is_none(),
        "worker spawn must be rejected while direct drain holds ownership"
    );
    release.notify_one();
    let active_report = active_drain.await.expect("join drain").expect("drain ok");
    assert_eq!(active_report.settled, 1);
    shutdown(excl);

    // Part 4: shutdown before a newly spawned worker ever polls exits immediately without hanging.
    let dir_early = TestDir::new("grpc-early-shutdown-worker");
    let early = open_seeded(&dir_early, clock());
    early.shutdown();
    let early_worker = early
        .spawn_agent_outbox_worker(Arc::new(RecordingAckRunner {
            dispatches: Arc::new(Mutex::new(Vec::new())),
            empty_ack: false,
        }))
        .expect("early shutdown worker spawns and exits");
    tokio::time::timeout(Duration::from_secs(2), early_worker)
        .await
        .expect("worker spawned after shutdown exits immediately")
        .expect("worker ok");
}

#[tokio::test]
async fn two_devices_same_request_id_steer_and_restart_same_agent_enqueue_distinct_outbox_rows() {
    use akort_daemon::mission::{
        AgentDispatch, AgentOutboxReport, AgentRunner, DispatchAck, DispatchError,
        OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_STEER, ReconcileOutcome, restart_intent_key,
        steer_intent_key,
    };
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    const PRINCIPAL: &str = "principal-shared";
    const DEV_A: &str = "device-a";
    const DEV_B: &str = "device-b";

    let dir = TestDir::new("multi-device-same-rid-outbox");
    let daemon = open_seeded(&dir, clock());
    daemon
        .host(|tx| {
            for (dev_id, secret) in [(DEV_A, "secret-a"), (DEV_B, "secret-b")] {
                tx.put(v1::Device {
                    r#ref: Some(tx.make_ref("devices", dev_id, 1)),
                    label: dev_id.to_owned(),
                    principal_id: PRINCIPAL.into(),
                    platform_key: "ios".into(),
                    revoked: false,
                    ..Default::default()
                });
                tx.internal().device_credentials.insert(
                    dev_id.to_owned(),
                    akort_daemon::daemon::credential_digest(dev_id, secret),
                );
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("register paired devices");

    let device_a = daemon
        .authenticate(Some(PRINCIPAL), Some(DEV_A), Some("secret-a"), false)
        .expect("auth device A");
    let device_b = daemon
        .authenticate(Some(PRINCIPAL), Some(DEV_B), Some("secret-b"), false)
        .expect("auth device B");

    let coord_turn = daemon
        .active_turn(ids::AGENT_COORDINATOR)
        .expect("coordinator turn")
        .0;
    let coord_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(ids::AGENT_COORDINATOR.into()),
        ..Default::default()
    };

    let stage_for = |device_id: &str, body: &str| {
        let bytes = body.as_bytes().to_vec();
        v1::StageBatchRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: rid(),
                target: Some(coord_target.clone()),
                expected_revision: 0,
                device_id: device_id.to_owned(),
            }),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            chunk: bytes.clone(),
            final_chunk: true,
            digest: akort_daemon::staging::digest(&bytes),
        }
    };

    let msg_a = daemon
        .submit(&device_a, stage_for(DEV_A, "steer-same-agent-from-a"))
        .await
        .expect("stage a")
        .result
        .expect("ref a");
    let msg_b = daemon
        .submit(&device_b, stage_for(DEV_B, "steer-same-agent-from-b"))
        .await
        .expect("stage b")
        .result
        .expect("ref b");

    let shared_steer_rid = rid();
    let steer_a = daemon
        .submit(
            &device_a,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_steer_rid.clone(),
                    target: Some(coord_target.clone()),
                    expected_revision: 0,
                    device_id: DEV_A.into(),
                }),
                turn_id: coord_turn.clone(),
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_a),
                promote_item_id: None,
            },
        )
        .await
        .expect("device A steer");
    assert_eq!(phase(&steer_a), v1::ReceiptPhase::Accepted);

    let steer_b = daemon
        .submit(
            &device_b,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_steer_rid.clone(),
                    target: Some(coord_target),
                    expected_revision: 0,
                    device_id: DEV_B.into(),
                }),
                turn_id: coord_turn,
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_b),
                promote_item_id: None,
            },
        )
        .await
        .expect("device B steer");
    assert_eq!(phase(&steer_b), v1::ReceiptPhase::Accepted);

    let key_steer_a = steer_intent_key(ids::AGENT_COORDINATOR, PRINCIPAL, DEV_A, &shared_steer_rid);
    let key_steer_b = steer_intent_key(ids::AGENT_COORDINATOR, PRINCIPAL, DEV_B, &shared_steer_rid);
    let steer_keys: BTreeSet<String> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn
                .prepare("SELECT intent_key FROM outbox WHERE kind = ?1 AND state = 'pending'")?;
            let rows = stmt.query_map([OUTBOX_KIND_STEER], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<BTreeSet<_>, _>>()?)
        })
        .await
        .expect("query steer outbox keys");
    assert_eq!(
        steer_keys,
        BTreeSet::from([key_steer_a.clone(), key_steer_b.clone()]),
        "two devices sharing client_request_id on the same agent must enqueue distinct steer rows"
    );

    struct KeyFilterRunner {
        allow_keys: BTreeSet<String>,
        dispatched: Arc<Mutex<Vec<String>>>,
    }
    impl AgentRunner for KeyFilterRunner {
        fn dispatch(
            &self,
            intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            let allowed = self.allow_keys.contains(&intent.intent_key);
            let key = intent.intent_key;
            let dispatched = self.dispatched.clone();
            Box::pin(async move {
                if allowed {
                    dispatched.lock().expect("lock").push(key.clone());
                    Ok(DispatchAck::new(format!("ack-{key}")))
                } else {
                    Err(DispatchError::Transient("defer key".into()))
                }
            })
        }
        fn reconcile(
            &self,
            _intent_key: &str,
        ) -> akort_daemon::Io<'_, Result<ReconcileOutcome, DispatchError>> {
            Box::pin(async { Ok(ReconcileOutcome::NotExecuted) })
        }
    }

    async fn receipt_phase(
        daemon: &akort_daemon::AkortDaemon,
        actor: &akort_daemon::Actor,
        request_id: &str,
    ) -> v1::ReceiptPhase {
        match daemon
            .get_receipt(
                actor,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: actor.device.clone(),
                    client_request_id: request_id.to_owned(),
                },
            )
            .await
            .expect("get_receipt")
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => phase(&receipt),
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    let dispatched = Arc::new(Mutex::new(Vec::new()));
    let pass1 = daemon
        .drain_agent_outbox(&KeyFilterRunner {
            allow_keys: BTreeSet::from([key_steer_a.clone()]),
            dispatched: dispatched.clone(),
        })
        .await
        .expect("drain pass 1");
    assert_eq!(
        pass1,
        AgentOutboxReport {
            claimed: 2,
            settled: 1,
            retryable: 1,
            failed: 0,
            retried: 0,
            uncertain: 0,
        }
    );
    assert_eq!(
        receipt_phase(&daemon, &device_a, &shared_steer_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        receipt_phase(&daemon, &device_b, &shared_steer_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let pass2 = daemon
        .drain_agent_outbox(&KeyFilterRunner {
            allow_keys: BTreeSet::from([key_steer_b.clone()]),
            dispatched: dispatched.clone(),
        })
        .await
        .expect("drain pass 2");
    assert_eq!(
        pass2,
        AgentOutboxReport {
            claimed: 1,
            settled: 1,
            retryable: 0,
            failed: 0,
            retried: 0,
            uncertain: 0,
        }
    );
    assert_eq!(
        receipt_phase(&daemon, &device_b, &shared_steer_rid).await,
        v1::ReceiptPhase::Completed
    );

    let shared_restart_rid = rid();
    let restart_a = daemon
        .submit(
            &device_a,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_restart_rid.clone(),
                    target: Some(entity(ids::AGENT_CLIENT)),
                    expected_revision: 0,
                    device_id: DEV_A.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device A restart");
    assert_eq!(phase(&restart_a), v1::ReceiptPhase::Accepted);

    let restart_b = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_restart_rid.clone(),
                    target: Some(entity(ids::AGENT_CLIENT)),
                    expected_revision: 0,
                    device_id: DEV_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
            },
        )
        .await
        .expect("device B restart");
    assert_eq!(phase(&restart_b), v1::ReceiptPhase::Accepted);

    let key_restart_a =
        restart_intent_key(ids::AGENT_CLIENT, PRINCIPAL, DEV_A, &shared_restart_rid);
    let key_restart_b =
        restart_intent_key(ids::AGENT_CLIENT, PRINCIPAL, DEV_B, &shared_restart_rid);
    let restart_keys: BTreeSet<String> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn
                .prepare("SELECT intent_key FROM outbox WHERE kind = ?1 AND state = 'pending'")?;
            let rows = stmt.query_map([OUTBOX_KIND_RESTART_AGENT], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<BTreeSet<_>, _>>()?)
        })
        .await
        .expect("query restart outbox keys");
    assert_eq!(
        restart_keys,
        BTreeSet::from([key_restart_a.clone(), key_restart_b.clone()]),
        "two devices sharing client_request_id on the same agent must enqueue distinct restart rows"
    );

    let restart_pass = daemon
        .drain_agent_outbox(&KeyFilterRunner {
            allow_keys: BTreeSet::from([key_restart_a, key_restart_b]),
            dispatched,
        })
        .await
        .expect("drain restarts");
    // Stale-intent rule: device B's later restart moved the turn, so device A's earlier restart settles stale.
    assert_eq!((restart_pass.settled, restart_pass.failed), (1, 1));
    assert_eq!(
        receipt_phase(&daemon, &device_a, &shared_restart_rid).await,
        v1::ReceiptPhase::Failed
    );
    assert_eq!(
        receipt_phase(&daemon, &device_b, &shared_restart_rid).await,
        v1::ReceiptPhase::Completed
    );

    shutdown(daemon);
}

#[tokio::test]
async fn colon_containing_actor_and_device_do_not_collide_in_outbox_keys() {
    use akort_daemon::mission::{
        AgentDispatch, AgentRunner, DispatchAck, DispatchError, OUTBOX_KIND_RESTART_AGENT,
        OUTBOX_KIND_STEER, restart_intent_key, steer_intent_key,
    };
    use std::collections::BTreeSet;

    const ACTOR_A: &str = "a:b";
    const DEV_A: &str = "c";
    const ACTOR_B: &str = "a";
    const DEV_B: &str = "b:c";

    let dir = TestDir::new("colon-outbox-keys");
    let daemon = open_seeded(&dir, clock());
    daemon
        .host(|tx| {
            for (principal, dev_id, secret) in
                [(ACTOR_A, DEV_A, "sec-col-a"), (ACTOR_B, DEV_B, "sec-col-b")]
            {
                tx.put(v1::Device {
                    r#ref: Some(tx.make_ref("devices", dev_id, 1)),
                    label: dev_id.to_owned(),
                    principal_id: principal.into(),
                    platform_key: "ios".into(),
                    revoked: false,
                    ..Default::default()
                });
                tx.internal().device_credentials.insert(
                    dev_id.to_owned(),
                    akort_daemon::daemon::credential_digest(dev_id, secret),
                );
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("register colon devices");

    let dev_a = daemon
        .authenticate(Some(ACTOR_A), Some(DEV_A), Some("sec-col-a"), false)
        .expect("auth dev a");
    let dev_b = daemon
        .authenticate(Some(ACTOR_B), Some(DEV_B), Some("sec-col-b"), false)
        .expect("auth dev b");

    let coord_turn = daemon
        .active_turn(ids::AGENT_COORDINATOR)
        .expect("coordinator turn")
        .0;
    let coord_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(ids::AGENT_COORDINATOR.into()),
        ..Default::default()
    };

    let stage_msg = |device_id: &str, body: &str| {
        let bytes = body.as_bytes().to_vec();
        v1::StageBatchRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: rid(),
                target: Some(coord_target.clone()),
                expected_revision: 0,
                device_id: device_id.to_owned(),
            }),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            chunk: bytes.clone(),
            final_chunk: true,
            digest: akort_daemon::staging::digest(&bytes),
        }
    };

    let msg_a = daemon
        .submit(&dev_a, stage_msg(DEV_A, "steer-from-colon-a"))
        .await
        .expect("stage a")
        .result
        .expect("ref a");
    let msg_b = daemon
        .submit(&dev_b, stage_msg(DEV_B, "steer-from-colon-b"))
        .await
        .expect("stage b")
        .result
        .expect("ref b");

    let shared_steer_rid = rid();
    for (actor, dev_id, msg) in [(&dev_a, DEV_A, msg_a), (&dev_b, DEV_B, msg_b)] {
        let receipt = daemon
            .submit(
                actor,
                v1::SteerRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: shared_steer_rid.clone(),
                        target: Some(coord_target.clone()),
                        expected_revision: 0,
                        device_id: dev_id.into(),
                    }),
                    turn_id: coord_turn.clone(),
                    method: Some(v1::SteerMethod::SendNow as i32),
                    message_ref: Some(msg),
                    promote_item_id: None,
                },
            )
            .await
            .expect("submit steer");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
    }

    let key_steer_a = steer_intent_key(ids::AGENT_COORDINATOR, ACTOR_A, DEV_A, &shared_steer_rid);
    let key_steer_b = steer_intent_key(ids::AGENT_COORDINATOR, ACTOR_B, DEV_B, &shared_steer_rid);
    assert_ne!(key_steer_a, key_steer_b);
    let steer_keys: BTreeSet<String> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn
                .prepare("SELECT intent_key FROM outbox WHERE kind = ?1 AND state = 'pending'")?;
            let rows = stmt.query_map([OUTBOX_KIND_STEER], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<BTreeSet<_>, _>>()?)
        })
        .await
        .expect("query steer keys");
    assert_eq!(steer_keys, BTreeSet::from([key_steer_a, key_steer_b]));

    let shared_restart_rid = rid();
    for (actor, dev_id) in [(&dev_a, DEV_A), (&dev_b, DEV_B)] {
        let receipt = daemon
            .submit(
                actor,
                v1::RestartAgentRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: shared_restart_rid.clone(),
                        target: Some(entity(ids::AGENT_CLIENT)),
                        expected_revision: 0,
                        device_id: dev_id.into(),
                    }),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                },
            )
            .await
            .expect("submit restart");
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
    }

    let key_restart_a = restart_intent_key(ids::AGENT_CLIENT, ACTOR_A, DEV_A, &shared_restart_rid);
    let key_restart_b = restart_intent_key(ids::AGENT_CLIENT, ACTOR_B, DEV_B, &shared_restart_rid);
    assert_ne!(key_restart_a, key_restart_b);
    let restart_keys: BTreeSet<String> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn
                .prepare("SELECT intent_key FROM outbox WHERE kind = ?1 AND state = 'pending'")?;
            let rows = stmt.query_map([OUTBOX_KIND_RESTART_AGENT], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<BTreeSet<_>, _>>()?)
        })
        .await
        .expect("query restart keys");
    assert_eq!(restart_keys, BTreeSet::from([key_restart_a, key_restart_b]));

    struct AcceptAllRunner;
    impl AgentRunner for AcceptAllRunner {
        fn dispatch(
            &self,
            intent: AgentDispatch,
        ) -> akort_daemon::Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move { Ok(DispatchAck::new(format!("ack-{}", intent.intent_key))) })
        }
    }

    async fn receipt_phase(
        daemon: &akort_daemon::AkortDaemon,
        actor: &akort_daemon::Actor,
        request_id: &str,
    ) -> v1::ReceiptPhase {
        match daemon
            .get_receipt(
                actor,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: actor.device.clone(),
                    client_request_id: request_id.to_owned(),
                },
            )
            .await
            .expect("get_receipt")
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => phase(&receipt),
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    let drained = daemon
        .drain_agent_outbox(&AcceptAllRunner)
        .await
        .expect("drain colon outbox");
    // Stale-intent rule: device B's later restart supersedes device A's on the same agent.
    assert_eq!((drained.settled, drained.failed), (3, 1));
    assert_eq!(
        receipt_phase(&daemon, &dev_a, &shared_steer_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        receipt_phase(&daemon, &dev_b, &shared_steer_rid).await,
        v1::ReceiptPhase::Completed
    );
    // Stale-intent rule: the superseded restart's receipt fails instead of completing.
    assert_eq!(
        receipt_phase(&daemon, &dev_a, &shared_restart_rid).await,
        v1::ReceiptPhase::Failed
    );
    assert_eq!(
        receipt_phase(&daemon, &dev_b, &shared_restart_rid).await,
        v1::ReceiptPhase::Completed
    );

    shutdown(daemon);
}

mod t5_pairing {
    use super::*;
    use akort_daemon::daemon::{Actor, AkortDaemon};
    use akort_daemon::mesh::policy::{self, Rpc, Verdict};
    use akort_daemon::mesh::{
        ChannelBinding, ConnCtx, DeviceGrant, Locality, MeshPeer, PeerPin, Scope, ScopeSet,
        Transport,
    };
    use akort_mesh::canon;
    use akort_mesh::pake;
    use ed25519_dalek::SigningKey;
    use prost::Message;

    const PEER_ENV: &str = "env-peer";

    fn ctx(transport: Transport) -> ConnCtx {
        ConnCtx {
            locality: Locality::Remote,
            transport,
            binding: match transport {
                Transport::Tls => ChannelBinding::TlsExporter([1; 32]),
                Transport::MeshNoise | Transport::CoordNoise => ChannelBinding::Noise([1; 32]),
                _ => ChannelBinding::Unbound,
            },
            mesh_peer: None,
            device_static: None,
        }
    }

    fn peer_ctx(env: &str, noise_static: u8) -> ConnCtx {
        ConnCtx {
            mesh_peer: Some(MeshPeer {
                env_id: env.into(),
                noise_static: [noise_static; 32],
            }),
            ..ctx(Transport::MeshNoise)
        }
    }

    fn peer_actor(env: &str) -> Actor {
        let id = format!("peer:{env}");
        Actor::device(id.clone(), id)
    }

    fn begin(device_id: &str) -> v1::BeginPairingRequest {
        v1::BeginPairingRequest {
            meta: meta(local(), 0),
            identity: Some(v1::DeviceIdentity {
                device_id: device_id.into(),
                public_key: "legacy-key".into(),
                ..Default::default()
            }),
        }
    }

    #[tokio::test]
    async fn legacy_pairing_is_local_owner_only_and_never_shadows_mesh_keys() {
        let dir = TestDir::new("t5-legacy");
        let daemon = open_seeded(&dir, clock());
        let begin_rpc = Rpc::command("BeginPairingRequest");
        for transport in [Transport::Tls, Transport::MeshNoise, Transport::CoordNoise] {
            assert_eq!(
                policy::check(begin_rpc, &owner(), &ctx(transport), None),
                Verdict::Deny,
                "owner legacy pairing over {transport:?}"
            );
            let legacy_read = policy::check(
                Rpc::ExistingRead,
                &Actor::device("owner", "legacy-phone"),
                &ctx(transport),
                None,
            );
            assert_eq!(
                legacy_read == Verdict::Deny,
                transport != Transport::Tls,
                "legacy bearer over {transport:?}"
            );
        }

        let not_owner = Actor::owner_with("delegate", owner().device);
        assert_rejected(
            &daemon
                .submit(&not_owner, begin("tablet"))
                .await
                .expect("decision runs"),
            v1::IssueCode::PermissionDenied,
        );
        assert_rejected(
            &daemon
                .submit(&owner(), begin("peer:env-x"))
                .await
                .expect("submit"),
            v1::IssueCode::InvalidArgument,
        );
        let grant = DeviceGrant {
            device_id: "mesh-phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: [1; 32],
            x25519_pub: [2; 32],
            scopes: ScopeSet::of(&[Scope::Read]),
            revoked: false,
        };
        daemon
            .host(move |tx| akort_daemon::mesh::insert_device_key(tx, &grant, b"cert", 0))
            .await
            .expect("host")
            .expect("insert");
        assert_rejected(
            &daemon
                .submit(&owner(), begin("mesh-phone"))
                .await
                .expect("submit"),
            v1::IssueCode::RevisionConflict,
        );
        assert_accepted(
            &daemon
                .submit(&owner(), begin("tablet"))
                .await
                .expect("submit"),
        );
    }

    const OTHER_ENV: &str = "env-other";

    fn envelope(
        key: &SigningKey,
        origin: &str,
        destination: &str,
        message_id: &str,
    ) -> v1::PeerEnvelope {
        signed_envelope(key, origin, destination, message_id, &[], 1_700_000_000_000)
    }

    fn signed_envelope(
        key: &SigningKey,
        origin: &str,
        destination: &str,
        message_id: &str,
        payload: &[u8],
        sent_at_ms: u64,
    ) -> v1::PeerEnvelope {
        let payload = payload.to_vec();
        let signature = canon::sign(
            key,
            &canon::peer_envelope(&canon::PeerEnvelopeFields {
                origin_env_id: origin,
                destination_env_id: destination,
                message_id,
                sent_at_ms,
                payload: &payload,
            }),
        );
        v1::PeerEnvelope {
            origin_env_id: origin.into(),
            destination_env_id: destination.into(),
            message_id: message_id.into(),
            sent_at: canon::timestamp_from_ms(sent_at_ms).ok(),
            payload,
            origin_ed25519_sig: signature.to_vec(),
        }
    }

    fn deliver(
        actor: &Actor,
        origin_id: &str,
        envelope: v1::PeerEnvelope,
    ) -> v1::DeliverPeerMessageRequest {
        v1::DeliverPeerMessageRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: rid(),
                target: Some(local()),
                expected_revision: 0,
                device_id: actor.device.clone(),
            }),
            origin_id: origin_id.into(),
            message_id: envelope.message_id.clone(),
            payload_ref: Some(v1::Ref {
                kind: "peer_payloads".into(),
                id: envelope.message_id.clone(),
                ..Default::default()
            }),
            envelope: Some(envelope),
        }
    }

    async fn pin(daemon: &AkortDaemon, env: &str, key: &SigningKey, noise_static: u8) {
        let pin = PeerPin {
            env_id: env.into(),
            ed25519_pub: key.verifying_key().to_bytes(),
            noise_x25519_pub: [noise_static; 32],
            sealing_x25519_pub: [noise_static.wrapping_add(1); 32],
            revoked: false,
        };
        daemon
            .host(move |tx| akort_daemon::mesh::pin_peer(tx, &pin, 0))
            .await
            .expect("host")
            .expect("pin");
    }

    fn inbox(daemon: &AkortDaemon) -> i64 {
        count(
            daemon,
            "SELECT COUNT(*) FROM entities WHERE kind = 'host_receipts'",
        )
    }

    fn assert_denied(outcome: Result<v1::Receipt, tonic::Status>, case: &str) {
        match outcome {
            Ok(receipt) => assert_eq!(
                issue(&receipt),
                Some(v1::IssueCode::PermissionDenied),
                "{case}: {receipt:?}"
            ),
            Err(status) => assert_eq!(
                status.code(),
                tonic::Code::PermissionDenied,
                "{case}: {status:?}"
            ),
        }
    }

    #[tokio::test]
    async fn deliver_peer_message_route_denies_spoofed_forged_revoked_and_non_peer_callers() {
        let dir = TestDir::new("t5-inbox");
        let daemon = open_seeded(&dir, clock());
        let here = daemon.environment_id().to_owned();
        let key = SigningKey::from_bytes(&[8; 32]);
        let other_key = SigningKey::from_bytes(&[18; 32]);
        pin(&daemon, PEER_ENV, &key, 5).await;
        pin(&daemon, OTHER_ENV, &other_key, 15).await;
        let peer = peer_actor(PEER_ENV);
        let other = peer_actor(OTHER_ENV);
        let via_peer = peer_ctx(PEER_ENV, 5);
        let via_other = peer_ctx(OTHER_ENV, 15);

        let mut unsigned = envelope(&key, PEER_ENV, &here, "m-unsigned");
        unsigned.origin_ed25519_sig.clear();
        let mut tampered = envelope(&key, PEER_ENV, &here, "m-tampered");
        tampered.payload = b"other".to_vec();
        let denied = [
            (
                "spoofed origin",
                &other,
                &via_other,
                deliver(&other, PEER_ENV, envelope(&key, PEER_ENV, &here, "m-spoof")),
            ),
            (
                "spoofed origin_id",
                &peer,
                &via_peer,
                deliver(
                    &peer,
                    OTHER_ENV,
                    envelope(&key, PEER_ENV, &here, "m-spoof-id"),
                ),
            ),
            (
                "unsigned",
                &peer,
                &via_peer,
                deliver(&peer, PEER_ENV, unsigned),
            ),
            (
                "tampered",
                &peer,
                &via_peer,
                deliver(&peer, PEER_ENV, tampered),
            ),
            (
                "forged",
                &peer,
                &via_peer,
                deliver(
                    &peer,
                    PEER_ENV,
                    envelope(&other_key, PEER_ENV, &here, "m-forged"),
                ),
            ),
            (
                "misrouted",
                &peer,
                &via_peer,
                deliver(
                    &peer,
                    PEER_ENV,
                    envelope(&key, PEER_ENV, "env-elsewhere", "m-misrouted"),
                ),
            ),
            (
                "wrong static",
                &peer,
                &via_other,
                deliver(&peer, PEER_ENV, envelope(&key, PEER_ENV, &here, "m-static")),
            ),
        ];
        for (case, actor, ctx, request) in denied {
            assert_denied(daemon.submit_from(actor, ctx, request).await, case);
            assert_eq!(inbox(&daemon), 0, "{case} wrote nothing");
        }
        let owner_actor = owner();
        assert_denied(
            daemon
                .submit_from(
                    &owner_actor,
                    &ConnCtx::from_peer_transport(akort_daemon::daemon::PeerTransport::UnixSocket),
                    deliver(
                        &owner_actor,
                        PEER_ENV,
                        envelope(&key, PEER_ENV, &here, "m-owner"),
                    ),
                )
                .await,
            "non-peer actor",
        );
        assert_eq!(inbox(&daemon), 0, "a non-peer actor wrote nothing");

        let signed = envelope(&key, PEER_ENV, &here, "m-ok");
        let first = deliver(&peer, PEER_ENV, signed.clone());
        let accepted = daemon
            .submit_from(&peer, &via_peer, first.clone())
            .await
            .expect("deliver");
        assert_accepted(&accepted);
        assert_eq!(inbox(&daemon), 1);
        assert_eq!(
            daemon
                .submit_from(&peer, &via_peer, first.clone())
                .await
                .expect("retry"),
            accepted,
            "the same peer's retry replays its own receipt"
        );

        let key_ok = akort_daemon::remote::peer_message_key(PEER_ENV, "m-ok");
        let row =
            |daemon: &AkortDaemon| daemon.read(|s| s.get::<v1::HostReceipt>(&key_ok).cloned());
        let phase_of =
            |daemon: &AkortDaemon| row(daemon).and_then(|r| r.receipt).and_then(|r| r.phase);
        assert_eq!(
            phase(&accepted),
            v1::ReceiptPhase::Accepted,
            "pending until applied"
        );
        assert_eq!(phase_of(&daemon), Some(v1::ReceiptPhase::Accepted as i32));

        let resign = |at: u64| signed_envelope(&key, PEER_ENV, &here, "m-ok", &[], at);
        let pending_retry = daemon
            .submit_from(
                &peer,
                &via_peer,
                deliver(&peer, PEER_ENV, resign(1_700_000_000_500)),
            )
            .await
            .expect("retry after a crash before completion");
        assert_eq!(
            phase(&pending_retry),
            v1::ReceiptPhase::Accepted,
            "re-apply, then complete"
        );
        assert_eq!(pending_retry.result, accepted.result);

        for attempt in ["complete", "completion is idempotent"] {
            daemon
                .host(|tx| akort_daemon::remote::complete_peer_message(tx, PEER_ENV, "m-ok"))
                .await
                .expect("host")
                .expect(attempt);
        }
        assert_eq!(phase_of(&daemon), Some(v1::ReceiptPhase::Completed as i32));

        let body_before = row(&daemon);
        let resigned = resign(1_700_000_000_999);
        assert_ne!(resigned.origin_ed25519_sig, signed.origin_ed25519_sig);
        let retried = daemon
            .submit_from(&peer, &via_peer, deliver(&peer, PEER_ENV, resigned))
            .await
            .expect("re-signed retry");
        assert_eq!(phase(&retried), v1::ReceiptPhase::Completed);
        assert_eq!(
            retried.result, accepted.result,
            "a re-signed retry gets the original HostReceipt ref"
        );
        assert_eq!(
            row(&daemon),
            body_before,
            "the stored HostReceipt is untouched"
        );
        assert_eq!(inbox(&daemon), 1, "applied exactly once");

        let altered = signed_envelope(
            &key,
            PEER_ENV,
            &here,
            "m-ok",
            // A decodable PeerPayload (DispatchHeartbeat{dispatch_id: "d"}) that differs from the first.
            &[0x12, 0x03, 0x0a, 0x01, b'd'],
            1_700_000_001_000,
        );
        assert_rejected(
            &daemon
                .submit_from(&peer, &via_peer, deliver(&peer, PEER_ENV, altered))
                .await
                .expect("conflicting payload"),
            v1::IssueCode::IdempotencyConflict,
        );
        assert_eq!(inbox(&daemon), 1);

        let mut replayed = first;
        replayed.meta.as_mut().unwrap().device_id = other.device.clone();
        assert_denied(
            daemon.submit_from(&other, &via_other, replayed).await,
            "another peer replaying the same message_id",
        );
        assert_eq!(inbox(&daemon), 1, "the cross-peer replay wrote nothing");

        daemon
            .host(|tx| akort_daemon::mesh::revoke_peer_pin(tx, PEER_ENV))
            .await
            .expect("host")
            .expect("revoke");
        assert_denied(
            daemon
                .submit_from(
                    &peer,
                    &via_peer,
                    deliver(&peer, PEER_ENV, envelope(&key, PEER_ENV, &here, "m-late")),
                )
                .await,
            "revoked peer",
        );
        assert_eq!(inbox(&daemon), 1, "a revoked peer wrote nothing");
    }

    #[test]
    fn peer_message_keys_never_collide_across_delimiters() {
        use akort_daemon::remote::peer_message_key;
        assert_ne!(
            peer_message_key("env-a:b", "c"),
            peer_message_key("env-a", "b:c")
        );
        assert_ne!(peer_message_key("env-a", ""), peer_message_key("", "env-a"));
        assert_eq!(
            peer_message_key("env-a", "m"),
            peer_message_key("env-a", "m")
        );
    }

    #[tokio::test]
    async fn handoff_mission_waits_for_the_s8_interlock() {
        let dir = TestDir::new("t5-handoff");
        let daemon = open_seeded(&dir, clock());
        let mission_rev = daemon.read(|s| {
            s.get::<v1::Mission>(ids::MISSION_LIVE)
                .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
                .expect("mission")
        });
        assert_accepted(
            &daemon
                .submit(
                    &owner(),
                    v1::PauseTreeRequest {
                        meta: meta(mission(ids::MISSION_LIVE), mission_rev),
                    },
                )
                .await
                .expect("pause"),
        );
        let checkpoint = daemon
            .read(|s| akort_daemon::remote::mission_checkpoint(s, ids::MISSION_LIVE))
            .expect("checkpoint");
        let handoff = || v1::HandoffMissionRequest {
            meta: meta(mission(ids::MISSION_LIVE), 0),
            destination_id: ids::ENV_STUDIO.into(),
            checkpoint_ref: Some(checkpoint.clone()),
            handoff_fence: 2,
        };
        let set_dispatch = |state: &'static str, promotion: &'static str| {
            daemon.host(move |tx| {
                tx.sql()
                    .execute(
                        "INSERT OR REPLACE INTO remote_dispatches
                           (dispatch_id, mission_id, lane_id, agent_id, peer_env_id, owner_epoch,
                            dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
                            promotion_state, updated_cursor)
                         VALUES ('d-1', ?1, 'lane-1', 'agent-1', 'env-studio', 1, 1, 'a', 'a', 0, ?2, ?3, 0)",
                        rusqlite::params![ids::MISSION_LIVE, state, promotion],
                    )
                    .map(|_| ())
                    .map_err(|_| akort_daemon::error::unsupported())
            })
        };
        for (state, promotion) in [("completed", "reserved"), ("running", "none")] {
            set_dispatch(state, promotion)
                .await
                .expect("host")
                .expect("row");
            assert_rejected(
                &daemon.submit(&owner(), handoff()).await.expect("handoff"),
                v1::IssueCode::OwnershipUncertain,
            );
        }
        set_dispatch("completed", "committed")
            .await
            .expect("host")
            .expect("row");
        assert_rejected(
            &daemon.submit(&owner(), handoff()).await.expect("handoff"),
            v1::IssueCode::GateBlocked,
        );
    }

    #[derive(Debug)]
    struct PinnedSpki([u8; 32]);

    impl akort_mesh::tls::SpkiPolicy for PinnedSpki {
        fn accepts(&self, spki_sha256: &[u8; 32], _now_ms: u64) -> bool {
            *spki_sha256 == self.0
        }
    }

    /// A pinned TLS h2 channel to `addr`, plus the RFC 9266 exporter the joiner observed on it.
    async fn tls_channel(
        addr: std::net::SocketAddr,
        spki: [u8; 32],
    ) -> (tonic::transport::Channel, [u8; 32]) {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = observed.clone();
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .expect("endpoint")
            .connect_with_connector(tower::service_fn(move |_: http::Uri| {
                let slot = slot.clone();
                async move {
                    let config = akort_mesh::tls::pinned_client_config(
                        std::sync::Arc::new(PinnedSpki(spki)),
                        &[akort_mesh::tls::ALPN_H2],
                    )
                    .map_err(std::io::Error::other)?;
                    let tcp = tokio::net::TcpStream::connect(addr).await?;
                    let name = rustls::pki_types::ServerName::try_from("akortd").expect("name");
                    let tls = tokio_rustls::TlsConnector::from(config)
                        .connect(name, tcp)
                        .await?;
                    let exporter = akort_mesh::tls::tls_exporter(tls.get_ref().1)
                        .map_err(std::io::Error::other)?;
                    *slot.lock().unwrap() = Some(exporter);
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
                }
            }))
            .await
            .expect("tls connect");
        let exporter = observed.lock().unwrap().expect("exporter observed");
        (channel, exporter)
    }

    #[tokio::test]
    async fn pairing_rpcs_pair_over_tls_and_refuse_unbound_loopback() {
        let dir = TestDir::new("t5-grpc-pair");
        let daemon = open_seeded(&dir, clock());
        let spki = daemon
            .mesh()
            .host_keys()
            .expect("keys")
            .tls_leaf
            .spki_sha256;
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let shutdown = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
            let _ = rx.wait_for(|stop| *stop).await;
        };
        let plain = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let plain_addr = plain.local_addr().expect("addr");
        let plain_server = tokio::spawn(akort_daemon::serve_with_shutdown(
            plain,
            daemon.clone(),
            shutdown(stopped.clone()),
        ));
        let tls = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let tls_addr = tls.local_addr().expect("addr");
        let tls_server = tokio::spawn(
            akort_daemon::mesh::transport::serve_tls_listener_with_shutdown(
                daemon.clone(),
                tls,
                shutdown(stopped.clone()),
            ),
        );
        let loopback = tonic::transport::Endpoint::from_shared(format!("http://{plain_addr}"))
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        let mut owner_env =
            EnvironmentServiceClient::with_interceptor(loopback.clone(), owner_auth(&daemon));
        let mut unbound = EnvironmentServiceClient::new(loopback);
        let (channel, exporter) = tls_channel(tls_addr, spki).await;
        let mut joiner = EnvironmentServiceClient::new(channel);

        let created = owner_env
            .create_pairing_offer(v1::CreatePairingOfferRequest {
                requested_scopes: vec!["read".into(), "forward".into()],
                ..Default::default()
            })
            .await
            .expect("owner creates an offer")
            .into_inner();
        let qr = created.qr.expect("qr");
        let denied = unbound
            .create_pairing_offer(v1::CreatePairingOfferRequest::default())
            .await
            .expect_err("offers are owner-only");
        assert_eq!(denied.code(), tonic::Code::Unauthenticated);

        let w = pake::password_scalar(&qr.secret, &pake::pake_salt_qr(&qr.offer_id)).unwrap();
        let start = |p_a: Vec<u8>| v1::PairStartRequest {
            offer: Some(v1::pair_start_request::Offer::OfferId(qr.offer_id.clone())),
            p_a,
        };
        let (_, p_a) = pake::Spake2::start(pake::Role::Joiner, &w).unwrap();
        let refused = unbound
            .pair_start(start(p_a))
            .await
            .expect_err("loopback has no binding");
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(
            refused
                .message()
                .starts_with(akort_daemon::mesh::pairing::CHANNEL_BINDING_REQUIRED)
        );

        let (spake, p_a) = pake::Spake2::start(pake::Role::Joiner, &w).unwrap();
        let started = joiner
            .pair_start(start(p_a))
            .await
            .expect("pair start")
            .into_inner();
        let context = started.context.expect("context");
        assert_eq!(context.scopes, vec!["forward", "read"]);
        let aad = akort_daemon::mesh::pairing::pair_aad(&context, &spki, &exporter).unwrap();
        let keys = spake
            .finish(
                &pake::identity_a(canon::JoinerKind::Device),
                &pake::identity_b(&context.origin_env_id),
                &started.p_b,
                &aad,
            )
            .expect("keys");
        keys.verify_peer_confirmation(&started.c_b)
            .expect("cB over the observed TLS binding");
        let join = v1::PairingJoin {
            device: Some(v1::DeviceIdentity {
                device_id: "grpc-phone".into(),
                label: "Phone".into(),
                ..Default::default()
            }),
            ed25519_pub: SigningKey::from_bytes(&[2; 32])
                .verifying_key()
                .to_bytes()
                .to_vec(),
            noise_x25519_pub: vec![3; 32],
            ..Default::default()
        };
        let finish = v1::PairFinishRequest {
            offer_id: qr.offer_id.clone(),
            attempt_id: started.attempt_id,
            c_a: keys.confirm_mine.to_vec(),
            join_ciphertext: keys
                .take_sealer()
                .and_then(|sealer| sealer.seal(&join.encode_to_vec()))
                .map(|sealed| sealed.into_bytes())
                .unwrap(),
        };
        let foreign = unbound
            .pair_finish(finish.clone())
            .await
            .expect_err("unbound finish");
        assert_eq!(foreign.code(), tonic::Code::FailedPrecondition);
        let finished = joiner
            .pair_finish(finish)
            .await
            .expect("pair finish")
            .into_inner();
        let result = v1::PairingResult::decode(
            keys.open_from_peer(&finished.result_ciphertext)
                .unwrap()
                .as_slice(),
        )
        .expect("result");
        assert!(
            result.bearer.is_some(),
            "a direct TLS device receives a bearer"
        );
        assert_eq!(result.cert.expect("cert").scopes, vec!["read", "forward"]);

        let pins = joiner
            .get_host_pins(v1::GetHostPinsRequest {})
            .await
            .expect("host pins are pre-auth")
            .into_inner()
            .pins
            .expect("pins");
        let record = pins.spki_rotation.clone().expect("rotation record");
        let origin_pub: [u8; 32] = pins.ed25519_pub.as_slice().try_into().unwrap();
        let rotation = akort_mesh::tls::RotationPolicy::new(pins.env_id.clone(), origin_pub);
        rotation
            .install(
                akort_daemon::mesh::pairing::rotation_message(&record).as_bytes(),
                &record.origin_ed25519_sig,
            )
            .expect("client accepts the signed record");
        assert!(akort_mesh::tls::SpkiPolicy::accepts(
            &rotation,
            &spki,
            record.issued_at_ms
        ));

        let _ = stop.send(true);
        plain_server.await.expect("join").expect("serve");
        tls_server.await.expect("join").expect("serve tls");
    }
}

/// A wired RPC: whatever it returns, it never answers with the pre-wiring `not_served` stub.
fn assert_served<T>(result: &Result<T, tonic::Status>, method: &str) {
    if let Err(status) = result {
        assert!(
            !status.message().contains("is not served yet"),
            "{method} still answers not_served: {status:?}"
        );
    }
}

/// `ListTabBindings` and `InvokeBrowserTool` are wired in `server.rs` and delegate into `browser`, whose
/// stub stays `Unimplemented` until `w4e-browser-host` lands.
fn assert_browser_pending<T: std::fmt::Debug>(result: Result<T, tonic::Status>, method: &str) {
    assert!(
        akort_daemon::browser::PENDING_RPCS.contains(&method),
        "{method} must be listed in browser::PENDING_RPCS"
    );
    assert_served(&result, method);
    let status = result.expect_err(method);
    assert_eq!(
        status.code(),
        tonic::Code::Unimplemented,
        "{method}: {status:?}"
    );
    assert_eq!(
        status.message(),
        method,
        "{method} reached the browser stub"
    );
}

#[tokio::test]
async fn wave4_rpcs_are_served_behind_authentication() {
    let dir = TestDir::new("wave4-served");
    let daemon = open_seeded(&dir, clock());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");
    let auth = owner_auth(&daemon);

    let anonymous = BrowserServiceClient::new(channel.clone())
        .invoke_browser_tool(v1::BrowserToolRequest::default())
        .await
        .expect_err("anonymous");
    assert_eq!(anonymous.code(), tonic::Code::Unauthenticated);

    let fetch = ArtifactServiceClient::with_interceptor(channel.clone(), auth.clone())
        .fetch_artifact(v1::FetchArtifactRequest {
            target: Some(local()),
            ..Default::default()
        })
        .await
        .map(|_| ());
    assert_served(&fetch, "FetchArtifact");
    let refused = fetch.expect_err("an empty artifact_id is refused by the wired handler");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused:?}");

    let mut browser = BrowserServiceClient::with_interceptor(channel.clone(), auth.clone());
    assert_browser_pending(
        browser
            .invoke_browser_tool(v1::BrowserToolRequest {
                target: Some(local()),
                ..Default::default()
            })
            .await,
        "InvokeBrowserTool",
    );
    assert_browser_pending(
        browser
            .list_tab_bindings(v1::ListTabBindingsRequest {
                window: window(10, ""),
            })
            .await,
        "ListTabBindings",
    );

    let mut plan = PlanServiceClient::with_interceptor(channel.clone(), auth.clone());
    let gate_target = v1::Target {
        node_id: Some(ids::NODE_MAP_VIEW.into()),
        entity_id: Some(ids::NODE_MAP_VIEW.into()),
        ..local()
    };
    let gate = plan
        .get_design_gate(gate_target)
        .await
        .expect("GetDesignGate is served")
        .into_inner();
    assert_eq!(
        gate.target.and_then(|t| t.node_id).as_deref(),
        Some(ids::NODE_MAP_VIEW)
    );
    let node_only = plan.get_design_gate(node(ids::NODE_MAP_VIEW)).await;
    assert_served(&node_only, "GetDesignGate");
    assert_eq!(
        node_only.expect_err("entity_id is required").code(),
        tonic::Code::InvalidArgument
    );

    let mut missions = MissionServiceClient::with_interceptor(channel.clone(), auth.clone());
    let grants = missions
        .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
            window: window(10, ""),
        })
        .await
        .expect("ListThreadReadGrants is served")
        .into_inner();
    assert!(grants.at.is_some(), "grants are read at a snapshot cut");

    let mut routing = RoutingServiceClient::with_interceptor(channel.clone(), auth.clone());
    let policy = routing
        .get_model_approval_policy(v1::GetModelApprovalPolicyRequest {
            target: Some(local()),
            role_key: ids::ROLE_PROBE.into(),
            model_key: ids::MODEL_CLAUDE_OPUS.into(),
        })
        .await
        .expect("GetModelApprovalPolicy is served")
        .into_inner();
    assert_eq!(policy.role_key, ids::ROLE_PROBE);
    assert_eq!(policy.model_key, ids::MODEL_CLAUDE_OPUS);
    routing
        .list_account_sources(v1::ListAccountSourcesRequest {
            window: window(10, ""),
        })
        .await
        .expect("ListAccountSources is served");

    let bounded = missions
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    thread_id: Some(ids::THREAD_MAP_VIEW.into()),
                    ..local()
                }),
                ..Default::default()
            }),
            bounds: Some(v1::TranscriptReadBounds {
                max_items: Some(2),
                ..Default::default()
            }),
        })
        .await
        .expect("bounded ListTranscript is served")
        .into_inner();
    assert!(!bounded.rows.is_empty() && bounded.rows.len() <= 2);
    assert!(bounded.page.is_none(), "a bounded read pages by ordinal");
    assert!(bounded.at.is_some());
    let unselected = missions
        .list_transcript(v1::ListTranscriptRequest {
            window: window(10, ""),
            bounds: Some(v1::TranscriptReadBounds {
                max_items: Some(2),
                ..Default::default()
            }),
        })
        .await;
    assert_served(&unselected, "ListTranscript");
    assert_eq!(
        unselected
            .expect_err("a bounded read needs one subject")
            .code(),
        tonic::Code::InvalidArgument
    );

    let adopt = plan
        .adopt_agent(v1::AdoptAgentRequest {
            meta: meta(node(ids::NODE_MAP_VIEW), 0),
            agent_id: ids::AGENT_COORDINATOR.into(),
        })
        .await;
    assert_served(&adopt, "AdoptAgent");
    let adopt = adopt.expect("AdoptAgent returns a receipt").into_inner();
    for pending in [
        akort_daemon::ipc::PENDING_RPCS,
        akort_daemon::browser::PENDING_RPCS,
        akort_daemon::updater::PENDING_RPCS,
    ] {
        assert!(!pending.contains(&"AdoptAgent"));
    }
    // This daemon has no workspace manager, so admission cannot collect the agent's worktree evidence.
    assert_rejected(&adopt, v1::IssueCode::Unsupported);

    let _ = stop.send(());
    server.await.expect("join").expect("serve");
}

fn files_containing(root: &std::path::Path, needle: &[u8]) -> Vec<std::path::PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if std::fs::read(&path)
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
            {
                hits.push(path);
            }
        }
    }
    hits
}

/// The wired account pool decided the command: a receipt, never the pre-wiring `Unsupported` stub.
fn assert_account_decision(receipt: &v1::Receipt) {
    assert_ne!(
        issue(receipt),
        Some(v1::IssueCode::Unsupported),
        "{receipt:?}"
    );
    assert!(
        matches!(
            phase(receipt),
            v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed | v1::ReceiptPhase::Rejected
        ),
        "{receipt:?}"
    );
}

fn custom_source(base_url: &str, secret_ref: &str) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account".into(),
            id: "acct-paste".into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: "local_v1".into(),
        label: "Gateway".into(),
        priority: 0,
        enabled: true,
        base_url: Some(base_url.into()),
        secret_ref: Some(secret_ref.into()),
        upstream_identity: "gateway-user".into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        home_path: None,
        generation: 1,
    }
}

#[tokio::test]
async fn pasted_account_credentials_never_reach_sqlite() {
    const PASTED_KEY: &str = "sk-ant-api03-PASTEDKEYCANARY";
    const URL_KEY: &str = "sk-ant-api03-URLKEYCANARY";
    const REF_NAME: &str = "REFNAMECANARY";
    const PATH_KEY: &str = "sk-ant-api03-PATHKEYCANARY";
    const SIGNED_QUERY: &str = "SIGNEDQUERYCANARY";
    const SIGNED_PATH: &str = "SIGNEDPATHCANARY";
    const OPAQUE_TOKEN: &str = "OPAQUETOKENCANARY";
    let dir = TestDir::new("wave4-pasted-key");
    let daemon = open_seeded(&dir, clock());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");
    let mut routing = RoutingServiceClient::with_interceptor(channel.clone(), owner_auth(&daemon));
    let receipts_before = count(&daemon, "SELECT COUNT(*) FROM receipts");

    let invalid = [
        custom_source("https://llm.example.test/v1", PASTED_KEY),
        custom_source(
            &format!("https://user:{URL_KEY}@llm.example.test/v1"),
            "vault:llm",
        ),
        custom_source(
            &format!("https://llm.example.test/v1?key={URL_KEY}"),
            "vault:llm",
        ),
    ];
    for source in invalid {
        let add = routing
            .add_account_source(v1::AddAccountSourceRequest {
                meta: meta(local(), 0),
                source: Some(source.clone()),
            })
            .await
            .expect_err("add refuses a pasted credential");
        assert_eq!(add.code(), tonic::Code::InvalidArgument, "{add:?}");
        let update = routing
            .update_account_source(v1::UpdateAccountSourceRequest {
                meta: meta(local(), 0),
                source: Some(source),
            })
            .await
            .expect_err("update refuses a pasted credential");
        assert_eq!(update.code(), tonic::Code::InvalidArgument, "{update:?}");
    }
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM receipts"),
        receipts_before,
        "a refused credential records no receipt"
    );

    let recorded = routing
        .add_account_source(v1::AddAccountSourceRequest {
            meta: meta(local(), 0),
            source: Some(custom_source(
                "https://llm.example.test/v1",
                &format!("vault:{REF_NAME}"),
            )),
        })
        .await
        .expect("a valid source reaches the account-pool decision")
        .into_inner();
    assert_account_decision(&recorded);

    let path_key = custom_source(
        &format!("https://llm.example.test/{PATH_KEY}/v1"),
        "vault:llm",
    );
    let add_meta = meta(local(), 0);
    let mut replays = Vec::new();
    for _attempt in 0..2 {
        let replayed = routing
            .add_account_source(v1::AddAccountSourceRequest {
                meta: add_meta.clone(),
                source: Some(path_key.clone()),
            })
            .await
            .expect("a key in a valid URL path still reaches the decision")
            .into_inner();
        assert_account_decision(&replayed);
        replays.push(replayed);
    }
    assert_eq!(
        replays[0], replays[1],
        "a replay returns the recorded receipt"
    );
    let updated = routing
        .update_account_source(v1::UpdateAccountSourceRequest {
            meta: meta(local(), 0),
            source: Some(path_key),
        })
        .await
        .expect("update reaches the decision")
        .into_inner();
    assert_account_decision(&updated);

    let mut plan = PlanServiceClient::with_interceptor(channel.clone(), owner_auth(&daemon));
    for external in [
        format!("https://figma.example.test/file/abc.fig?token={SIGNED_QUERY}"),
        format!("https://bucket.example.test/{SIGNED_PATH}/home.fig"),
        format!("figma:{OPAQUE_TOKEN}"),
    ] {
        let attached = plan
            .attach_design(v1::AttachDesignRequest {
                meta: meta(local(), 0),
                source: Some(v1::attach_design_request::Source::ExternalRef(external)),
                content_digest: "0".repeat(64),
            })
            .await
            .expect("a signed external ref reaches the decision")
            .into_inner();
        assert_rejected(&attached, v1::IssueCode::InvalidArgument);
    }

    let approve = routing
        .approve_model(v1::ApproveModelRequest {
            meta: meta(local(), 0),
            request_id: "req-1".into(),
            binding: Some(v1::ModelApprovalBinding {
                role_key: "implementer".into(),
                route_spec: "implementer/primary".into(),
                selected_model: "m".into(),
                reasoning_effort: "high".into(),
                account_id: "acct".into(),
                account_generation: 0,
                policy_revision: 1,
            }),
        })
        .await
        .expect_err("generation 0 is refused");
    assert_eq!(approve.code(), tonic::Code::InvalidArgument);
    let policy = routing
        .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
            meta: meta(local(), 0),
            policy: Some(v1::ModelApprovalPolicy {
                role_key: "implementer".into(),
                model_key: "m".into(),
                require_owner_approval: true,
                min_remaining_quota_pct: Some(101),
                policy_revision: 1,
            }),
        })
        .await
        .expect_err("a 101% floor is refused");
    assert_eq!(policy.code(), tonic::Code::InvalidArgument);

    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
    for needle in [
        PASTED_KEY,
        URL_KEY,
        REF_NAME,
        PATH_KEY,
        SIGNED_QUERY,
        SIGNED_PATH,
        OPAQUE_TOKEN,
    ] {
        assert_eq!(
            files_containing(dir.path(), needle.as_bytes()),
            Vec::<std::path::PathBuf>::new(),
            "{needle} persisted"
        );
    }
}

#[tokio::test]
async fn wave4_commands_mirror_0012_before_any_receipt() {
    let dir = TestDir::new("wave4-0012-mirror");
    let daemon = open_seeded(&dir, clock());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");
    let auth = owner_auth(&daemon);
    let mut routing = RoutingServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut missions = MissionServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut browser = BrowserServiceClient::with_interceptor(channel.clone(), auth.clone());
    let mut plan = PlanServiceClient::with_interceptor(channel.clone(), auth);
    let receipts_before = count(&daemon, "SELECT COUNT(*) FROM receipts");
    let refused = |result: Result<tonic::Response<v1::Receipt>, tonic::Status>, what: &str| {
        let status = result.expect_err(what);
        assert_eq!(
            status.code(),
            tonic::Code::InvalidArgument,
            "{what}: {status:?}"
        );
    };

    let mut fresh = custom_source("https://llm.example.test/v1", "vault:llm");
    fresh.generation = 0;
    refused(
        routing
            .add_account_source(v1::AddAccountSourceRequest {
                meta: meta(local(), 0),
                source: Some(fresh),
            })
            .await,
        "generation 0",
    );
    refused(
        routing
            .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
                meta: meta(local(), 0),
                policy: Some(v1::ModelApprovalPolicy {
                    role_key: "implementer".into(),
                    model_key: "m".into(),
                    require_owner_approval: true,
                    min_remaining_quota_pct: None,
                    policy_revision: 0,
                }),
            })
            .await,
        "policy revision 0",
    );
    refused(
        missions
            .create_thread_read_grant(v1::CreateThreadReadGrantRequest {
                meta: meta(local(), 0),
                thread_id: "thread-1".into(),
                grantee_id: "agent-1".into(),
                grantee_kind: None,
            })
            .await,
        "grant without a grantee kind",
    );
    refused(
        browser
            .bind_tab(v1::BindTabRequest {
                meta: meta(local(), 0),
                binding: Some(v1::BrowserTabBinding::default()),
            })
            .await,
        "binding without attachment state",
    );
    refused(
        plan.approve_design(v1::ApproveDesignRequest {
            meta: meta(local(), 0),
            artifact_revision: 0,
            content_digest: "0".repeat(64),
        })
        .await,
        "design revision 0",
    );
    refused(
        plan.revise_design(v1::ReviseDesignRequest {
            meta: meta(local(), 0),
            artifact_revision: 0,
            feedback: "x".into(),
        })
        .await,
        "revise revision 0",
    );
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM receipts"),
        receipts_before,
        "refusals record no receipt"
    );

    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}
