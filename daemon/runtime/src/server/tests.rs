use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use akort_rpc::v1::mission_service_server::MissionService;
use akort_rpc::v1::schedule_service_server::ScheduleService;
use hyper_util::rt::TokioIo;
use tonic::metadata::MetadataValue;

use super::*;
use crate::clock::ManualClock;
use crate::daemon::{DaemonConfig, UNIX_SOCKET_FILE};
use crate::fixture::{at, ids};

#[tokio::test]
async fn uds_channel_enforces_0600_session_token_and_agent_scoping() {
    let base = if std::env::temp_dir().as_os_str().len() > 50 {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let suffix = &uuid::Uuid::now_v7().simple().to_string()[..12];
    let dir = base.join(format!("akort-uds-{suffix}"));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let socket_path: PathBuf = dir.join(UNIX_SOCKET_FILE);
    let listener = bind_uds(&socket_path).await.expect("bind uds");
    let mode = std::fs::metadata(&socket_path)
        .expect("sock metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_daemon = daemon.clone();
    let server_task = tokio::spawn(async move {
        serve_unix_listener_with_shutdown(listener, server_daemon, async move {
            let _ = stop_rx.await;
        })
        .await
    });

    let connect_path = socket_path.clone();
    let channel = tonic::transport::Endpoint::try_from("http://[::]:50051")
        .expect("endpoint")
        .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
            let path = connect_path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await
        .expect("connect uds");

    let mut missions =
        akort_rpc::v1::mission_service_client::MissionServiceClient::new(channel.clone());
    let mut plan = akort_rpc::v1::plan_service_client::PlanServiceClient::new(channel.clone());
    let mut events =
        akort_rpc::v1::event_stream_service_client::EventStreamServiceClient::new(channel.clone());

    let unauth = missions
        .list_missions(v1::ListMissionsRequest::default())
        .await
        .expect_err("unauthenticated UDS call must fail");
    assert_eq!(unauth.code(), tonic::Code::Unauthenticated);

    let mut authed_req = tonic::Request::new(v1::ListMissionsRequest::default());
    authed_req.metadata_mut().insert(
        CREDENTIAL_HEADER,
        MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
    );
    let list = missions
        .list_missions(authed_req)
        .await
        .expect("authenticated owner UDS call succeeds")
        .into_inner();
    assert!(!list.rows.is_empty());

    let bearer = "akort-agent:tok-uds-w1:0123456789abcdef0123456789abcdef";
    let digest = authz::token_digest_hex(bearer);
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES ('tok-uds-w1', 'agent-w001', 'implementer', ?1, 1, 1, ?2, 0)",
                    rusqlite::params![ids::MISSION_LIVE, digest],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("insert");

    let mut agent_missions_req = tonic::Request::new(v1::ListMissionsRequest::default());
    agent_missions_req.metadata_mut().insert(
        CREDENTIAL_HEADER,
        MetadataValue::try_from(bearer).expect("metadata"),
    );
    assert_eq!(
        missions
            .list_missions(agent_missions_req)
            .await
            .expect_err("agent denied HostAdmin ListMissions over UDS")
            .code(),
        tonic::Code::PermissionDenied
    );

    let mut agent_nodes_req = tonic::Request::new(v1::ListNodesRequest::default());
    agent_nodes_req.metadata_mut().insert(
        CREDENTIAL_HEADER,
        MetadataValue::try_from(bearer).expect("metadata"),
    );
    let nodes = plan
        .list_nodes(agent_nodes_req)
        .await
        .expect("agent allowed Plan ListNodes over UDS")
        .into_inner();
    assert!(!nodes.rows.is_empty());

    let (_tx, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(1);
    let mut agent_stream_req = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
    agent_stream_req.metadata_mut().insert(
        CREDENTIAL_HEADER,
        MetadataValue::try_from(bearer).expect("metadata"),
    );
    assert_eq!(
        events
            .sync_events(agent_stream_req)
            .await
            .expect_err("agent denied raw SyncEvents")
            .code(),
        tonic::Code::PermissionDenied
    );

    let _ = stop_tx.send(());
    server_task
        .await
        .expect("join server")
        .expect("server exit ok");
    let _ = std::fs::remove_file(&socket_path);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

fn device_request(ctx: ConnCtx, credential: Option<&str>) -> Request<v1::ListMissionsRequest> {
    let mut request = Request::new(v1::ListMissionsRequest::default());
    request.extensions_mut().insert(ctx);
    if let Some(credential) = credential {
        request
            .metadata_mut()
            .insert(DEVICE_HEADER, MetadataValue::from_static("phone"));
        request.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(credential).expect("metadata"),
        );
    }
    request
}

/// A TLS connection carries the acceptor's `ConnCtx` and no tonic `remote_addr`; the owner
/// token must still be judged remote, never as an in-process local call.
#[tokio::test]
async fn an_owner_token_over_tls_is_never_local_and_denied_on_owner_only_rpcs() {
    let dir = std::env::temp_dir().join(format!(
        "akort-owner-tls-{}",
        &uuid::Uuid::now_v7().simple().to_string()[..12]
    ));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let service = AkortService::new(daemon.clone());
    let owner_over = |ctx: Option<ConnCtx>| {
        let mut request = Request::new(());
        if let Some(ctx) = ctx {
            request.extensions_mut().insert(ctx);
        }
        request.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
        );
        request
    };
    let tls = ConnCtx {
        locality: mesh::Locality::Remote,
        transport: mesh::Transport::Tls,
        binding: mesh::ChannelBinding::TlsExporter([3; 32]),
        mesh_peer: None,
        device_static: None,
    };
    let over_tls = owner_over(Some(tls));
    assert!(over_tls.remote_addr().is_none(), "the gap the fix closes");
    assert!(
        service.authenticate(&over_tls).await.is_err(),
        "an owner token over TLS is not a local owner"
    );
    for rpc in [
        Rpc::CreatePairingOffer,
        Rpc::SetCredentialShare,
        Rpc::TransferCredentialOwner,
        Rpc::ForceFenceDispatch,
    ] {
        assert!(
            service.authorize(&over_tls, rpc).await.is_err(),
            "{rpc:?} over TLS"
        );
    }
    let local = owner_over(Some(ConnCtx::from_peer_transport(
        PeerTransport::UnixSocket,
    )));
    assert!(
        service
            .authorize(&local, Rpc::CreatePairingOffer)
            .await
            .is_ok(),
        "control: the same token over UDS is the owner"
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn revoked_grant_is_denied_on_the_next_call_and_after_restart() {
    use crate::mesh::{ChannelBinding, DeviceGrant, Locality, Scope, ScopeSet, Transport};
    let dir = std::env::temp_dir().join(format!("akort-revoke-{}", uuid::Uuid::now_v7()));
    let open = || {
        AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon")
    };
    let daemon = open();
    let grant = DeviceGrant {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        ed25519_pub: [1; 32],
        x25519_pub: [2; 32],
        scopes: ScopeSet::of(&[Scope::Read, Scope::Write]),
        revoked: false,
    };
    let digest = crate::daemon::credential_digest("phone", "phone-secret");
    daemon
        .host(move |tx| {
            let device_ref = tx.make_ref("devices", "phone", 1);
            tx.put(v1::Device {
                r#ref: Some(device_ref),
                principal_id: "owner".into(),
                ..Default::default()
            });
            tx.internal()
                .device_credentials
                .insert("phone".into(), digest);
            assert!(mesh::insert_device_key(tx, &grant, b"cert", 1)?);
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    let tls = ConnCtx {
        locality: Locality::Remote,
        transport: Transport::Tls,
        binding: ChannelBinding::TlsExporter([5; 32]),
        mesh_peer: None,
        device_static: None,
    };
    let coord = ConnCtx {
        transport: Transport::CoordNoise,
        binding: ChannelBinding::Noise([6; 32]),
        device_static: Some([2; 32]),
        ..tls.clone()
    };
    let calls = |daemon: Arc<AkortDaemon>| {
        let tls = tls.clone();
        let coord = coord.clone();
        async move {
            let service = AkortService::new(daemon);
            let bearer = service
                .list_missions(device_request(tls.clone(), Some("phone-secret")))
                .await
                .map(|_| ())
                .map_err(|status| status.code());
            let noise = service
                .list_missions(device_request(coord, None))
                .await
                .map(|_| ())
                .map_err(|status| status.code());
            let loopback = service
                .list_missions(device_request(
                    ConnCtx::from_peer_transport(PeerTransport::LoopbackTcp),
                    Some("phone-secret"),
                ))
                .await
                .map(|_| ())
                .map_err(|status| status.code());
            (bearer, noise, loopback)
        }
    };
    let (bearer, noise, loopback) = calls(daemon.clone()).await;
    assert_eq!(bearer, Ok(()), "TLS bearer with a read grant");
    assert_eq!(noise, Ok(()), "CoordNoise static resolves the device");
    assert_eq!(
        loopback,
        Err(tonic::Code::PermissionDenied),
        "grants are not usable outside S3's D transports"
    );

    let mut authz = daemon.mesh().subscribe_authz("phone");
    let revoke = v1::RevokeDeviceRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: "desktop-local".into(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        device_id: "phone".into(),
    };
    let receipt = daemon
        .submit(&Actor::owner(), revoke)
        .await
        .expect("revoke");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert!(
        authz.has_changed().expect("epoch open"),
        "open streams are told before the receipt returns"
    );
    authz.mark_unchanged();
    let (bearer, noise, _) = calls(daemon.clone()).await;
    assert!(
        bearer.is_err() && noise.is_err(),
        "next call is denied: {bearer:?} {noise:?}"
    );
    let revoked_in_sql: bool = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT revoked FROM device_keys WHERE device_id = 'phone'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("query");
    assert!(
        revoked_in_sql,
        "revoke marks device_keys in the same writer tx"
    );
    daemon.shutdown();
    drop(daemon);

    let reopened = open();
    assert!(
        reopened
            .mesh()
            .device_grant("phone")
            .expect("grant")
            .revoked
    );
    let (bearer, noise, _) = calls(reopened.clone()).await;
    assert!(
        bearer.is_err() && noise.is_err(),
        "still denied after restart"
    );
    reopened.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn peer_lease_release_retry_replays_and_a_rotated_pin_is_rejected_in_the_writer() {
    use crate::mesh::{ChannelBinding, Locality, MeshPeer, PeerPin, Transport};
    let dir = std::env::temp_dir().join(format!("akort-peer-lease-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
    )
    .expect("open daemon");
    let env = daemon.environment_id().to_owned();
    let pin = |key: u8| PeerPin {
        env_id: "env-b".into(),
        ed25519_pub: [1; 32],
        noise_x25519_pub: [key; 32],
        sealing_x25519_pub: [3; 32],
        revoked: false,
    };
    let first_pin = pin(0xA);
    daemon
        .host(move |tx| {
            mesh::pin_peer(tx, &first_pin, 1)?;
            tx.internal().resources.insert(
                "gpu".into(),
                crate::state::ResourceMeta {
                    capacity: 1,
                    ..Default::default()
                },
            );
            tx.sql()
                .execute(
                    "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id, lease_expires_at, state, last_contact_ms)
                     VALUES ('d1', 'r', 't', 's', 'env-b', 0, 'running', 0)",
                    [],
                )
                .map_err(|_| crate::error::unsupported())?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    let ctx = |key: u8| ConnCtx {
        locality: Locality::Remote,
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([4; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: "env-b".into(),
            noise_static: [key; 32],
        }),
        device_static: None,
    };
    let peer = Actor::device("peer:env-b", "peer:env-b");
    let meta = || {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: "peer:env-b".into(),
            target: Some(v1::Target {
                environment_id: env.clone(),
                ..Default::default()
            }),
            ..Default::default()
        })
    };
    let acquired = daemon
        .submit_from(
            &peer,
            &ctx(0xA),
            v1::AcquireLeaseRequest {
                meta: meta(),
                resource_key: "gpu".into(),
                holder_id: "d1".into(),
                slots: 1,
                ..Default::default()
            },
        )
        .await
        .expect("acquire");
    assert_eq!(acquired.phase, Some(v1::ReceiptPhase::Completed as i32));
    let lease = acquired.result.expect("lease ref");
    let release = v1::ReleaseLeaseRequest {
        meta: meta(),
        lease_id: lease.id.clone(),
        fence: acquired.revision,
    };
    let released = daemon
        .submit_from(&peer, &ctx(0xA), release.clone())
        .await
        .expect("release");
    assert_eq!(released.phase, Some(v1::ReceiptPhase::Completed as i32));
    let retried = daemon
        .submit_from(&peer, &ctx(0xA), release)
        .await
        .expect("an identical retry replays although the lease row is gone");
    assert_eq!(retried, released);

    let foreign = daemon
        .submit_from(
            &peer,
            &ctx(0xA),
            v1::AcquireLeaseRequest {
                meta: meta(),
                resource_key: "gpu".into(),
                holder_id: "someone-else".into(),
                slots: 1,
                ..Default::default()
            },
        )
        .await
        .expect_err("holder must be this peer's dispatch");
    assert_eq!(foreign.code(), tonic::Code::PermissionDenied);

    let queued_under_a = v1::AcquireLeaseRequest {
        meta: meta(),
        resource_key: "gpu".into(),
        holder_id: "d1".into(),
        slots: 1,
        ..Default::default()
    };
    let rotated = pin(0xB);
    daemon
        .host(move |tx| mesh::pin_peer(tx, &rotated, 2))
        .await
        .expect("host")
        .expect("rotate");
    let stale = daemon
        .submit_from(&peer, &ctx(0xA), queued_under_a)
        .await
        .expect_err("authenticated under the replaced key");
    assert_eq!(stale.code(), tonic::Code::PermissionDenied);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn bounded_list_transcript_honours_the_requested_read_cut() {
    let dir = std::env::temp_dir().join(format!(
        "akort-transcript-cut-{}",
        &uuid::Uuid::now_v7().simple().to_string()[..12]
    ));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let service = AkortService::new(daemon.clone());
    let read = |at: Option<v1::Cursor>| {
        let mut request = Request::new(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    thread_id: Some(ids::THREAD_COORDINATOR.into()),
                    ..Default::default()
                }),
                at,
                ..Default::default()
            }),
            bounds: Some(v1::TranscriptReadBounds {
                start: Some(v1::transcript_read_bounds::Start::Tail(5)),
                ..Default::default()
            }),
        });
        request
            .extensions_mut()
            .insert(ConnCtx::from_peer_transport(PeerTransport::UnixSocket));
        request.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
        );
        MissionService::list_transcript(&service, request)
    };
    let pinned = read(None)
        .await
        .expect("unpinned bounded read")
        .into_inner()
        .at
        .expect("bounded read returns its cut");
    read(Some(pinned.clone()))
        .await
        .expect("the cut a prior response returned is honoured");
    for (label, at) in [
        (
            "stale epoch",
            v1::Cursor {
                stream_epoch: format!("{}-old", pinned.stream_epoch),
                ..pinned.clone()
            },
        ),
        (
            "future cursor",
            v1::Cursor {
                cursor: pinned.cursor + 1,
                ..pinned.clone()
            },
        ),
    ] {
        let refused = read(Some(at)).await.expect_err(label);
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition, "{label}");
        assert_eq!(refused.message(), "SNAPSHOT_EXPIRED", "{label}");
    }

    // An out-of-band commit stands in for one SQLite holds before the writer publishes its head.
    let committed = pinned.cursor + 1;
    rusqlite::Connection::open(&daemon.store.path)
        .expect("side connection")
        .execute(
            "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body, scope, committed_at_ms) VALUES (?1, ?2, ?3, ?4, 'test', 'test', x'', x'', 0)",
            rusqlite::params![
                pinned.environment_id,
                pinned.stream_epoch,
                committed as i64,
                uuid::Uuid::now_v7().to_string()
            ],
        )
        .expect("commit past the published head");
    assert_eq!(daemon.cut().head, pinned.cursor, "in-memory head lags");
    let lagging = read(Some(v1::Cursor {
        cursor: committed,
        ..pinned.clone()
    }))
    .await
    .expect("a cursor committed in SQLite is honoured despite the lagging head")
    .into_inner()
    .at
    .expect("cut");
    assert_eq!(lagging.cursor, committed);
    let refused = read(Some(v1::Cursor {
        cursor: committed + 1,
        ..pinned.clone()
    }))
    .await
    .expect_err("still a future cursor against the pinned SQL cut");
    assert_eq!(refused.message(), "SNAPSHOT_EXPIRED");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn schedule_service_scopes_agent_list_and_pages_consistently() {
    let dir = std::env::temp_dir().join(format!(
        "akort-schedule-rpc-{}",
        &uuid::Uuid::now_v7().simple().to_string()[..12]
    ));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let lead_bearer = "akort-agent:tok-sched-lead:0123456789abcdef0123456789abcdef";
    let worker_bearer = "akort-agent:tok-sched-worker:abcdef0123456789abcdef0123456789";
    let lead_digest = authz::token_digest_hex(lead_bearer);
    let worker_digest = authz::token_digest_hex(worker_bearer);
    daemon
        .host(move |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", "proj-other", 1)),
                name: "Other Project".into(),
                ..Default::default()
            });
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES ('tok-sched-lead', ?1, 'coordinator', ?2, 1, 1, ?3, 0)",
                    rusqlite::params![ids::AGENT_COORDINATOR, ids::MISSION_LIVE, lead_digest],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES ('tok-sched-worker', 'agent-w001', 'implementer', ?1, 1, 1, ?2, 0)",
                    rusqlite::params![ids::MISSION_LIVE, worker_digest],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");

    let service = AkortService::new(daemon.clone());
    let env = daemon.environment_id().to_owned();
    let owner_token = daemon.owner_session_token().to_owned();
    fn authed_req<T>(body: T, token: &str) -> Request<T> {
        let mut req = Request::new(body);
        req.extensions_mut()
            .insert(ConnCtx::from_peer_transport(PeerTransport::UnixSocket));
        req.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(token).expect("metadata"),
        );
        req
    }
    let upsert = |label: &str, project_id: &str, every_ms: u64| v1::UpsertScheduledTaskRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            device_id: "desktop-local".to_owned(),
            target: Some(v1::Target {
                environment_id: env.clone(),
                ..Default::default()
            }),
            expected_revision: 0,
        }),
        project_id: Some(project_id.to_owned()),
        title: Some(format!("Task {label}")),
        prompt: Some("Run task".to_owned()),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                v1::IntervalTrigger { every_ms },
            )),
        }),
        enabled: Some(true),
        ..Default::default()
    };

    let t1 = ScheduleService::upsert_scheduled_task(
        &service,
        authed_req(upsert("rpc-1", ids::PROJECT_ATLAS, 120_000), &owner_token),
    )
    .await
    .expect("t1")
    .into_inner()
    .result
    .expect("ref")
    .id;
    let t2 = ScheduleService::upsert_scheduled_task(
        &service,
        authed_req(upsert("rpc-2", "proj-other", 60_000), &owner_token),
    )
    .await
    .expect("t2")
    .into_inner()
    .result
    .expect("ref")
    .id;

    // Owner sees both tasks ordered by next_run_at_ms and can page with page_size = 1.
    let p1 = ScheduleService::list_scheduled_tasks(
        &service,
        authed_req(
            v1::ListScheduledTasksRequest {
                window: Some(v1::Window {
                    page: Some(v1::PageRequest {
                        page_size: 1,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            &owner_token,
        ),
    )
    .await
    .expect("page 1")
    .into_inner();
    assert_eq!(p1.rows.len(), 1);
    assert_eq!(p1.rows[0].id, t2);
    let token = p1.page.expect("page").next_page_token;
    assert!(!token.is_empty());
    let p2 = ScheduleService::list_scheduled_tasks(
        &service,
        authed_req(
            v1::ListScheduledTasksRequest {
                window: Some(v1::Window {
                    page: Some(v1::PageRequest {
                        page_size: 1,
                        page_token: token,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            &owner_token,
        ),
    )
    .await
    .expect("page 2")
    .into_inner();
    assert_eq!(p2.rows.len(), 1);
    assert_eq!(p2.rows[0].id, t1);
    assert!(!p2.page.expect("page").has_more);

    // Coordinator agent listing with project_id: None is forced to its own project.
    let agent_list = ScheduleService::list_scheduled_tasks(
        &service,
        authed_req(v1::ListScheduledTasksRequest::default(), lead_bearer),
    )
    .await
    .expect("agent list")
    .into_inner();
    assert_eq!(agent_list.rows.len(), 1);
    assert_eq!(agent_list.rows[0].id, t1);

    // Coordinator denied listing another project; worker denied completely.
    assert_eq!(
        ScheduleService::list_scheduled_tasks(
            &service,
            authed_req(
                v1::ListScheduledTasksRequest {
                    project_id: Some("proj-other".into()),
                    ..Default::default()
                },
                lead_bearer,
            ),
        )
        .await
        .expect_err("cross-project denied")
        .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        ScheduleService::list_scheduled_tasks(
            &service,
            authed_req(v1::ListScheduledTasksRequest::default(), worker_bearer),
        )
        .await
        .expect_err("worker denied")
        .code(),
        tonic::Code::PermissionDenied
    );

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
