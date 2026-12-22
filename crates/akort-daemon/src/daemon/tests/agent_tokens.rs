use super::*;

#[tokio::test]
async fn session_token_persists_0600_and_removes_loopback_owner_bypass() {
    let dir = TempDir::new("session-token");
    let daemon = open_seeded(&dir);
    let token = daemon.owner_session_token().to_owned();
    assert_eq!(token.len(), 64);
    assert!(
        token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );

    let token_path = dir.0.join(SESSION_TOKEN_FILE);
    let on_disk = std::fs::read_to_string(&token_path).expect("read session.token");
    assert_eq!(on_disk, token);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&token_path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    assert_eq!(
        daemon
            .authenticate(None, None, None, true)
            .expect_err("loopback without credential must fail")
            .code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        daemon
            .authenticate(Some("owner"), Some("desktop-local"), None, true)
            .expect_err("loopback with device only must fail")
            .code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        daemon
            .authenticate(Some("owner"), Some("desktop-local"), Some(&token), false)
            .expect_err("remote TCP cannot use local session token")
            .code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        daemon
            .authenticate(None, Some(ids::DEVICE_PHONE), Some(&token), true)
            .expect_err("paired device cannot use owner session token")
            .code(),
        tonic::Code::Unauthenticated
    );

    let owner_actor = daemon
        .authenticate(Some("owner"), Some("desktop-local"), Some(&token), true)
        .expect("owner session token authenticates on loopback");
    assert_eq!(owner_actor.kind, ActorKind::Owner);
    assert_eq!(owner_actor.principal, "owner");
    assert_eq!(owner_actor.device, "desktop-local");

    let device_actor = daemon
        .authenticate(
            None,
            Some(ids::DEVICE_PHONE),
            Some(ids::DEVICE_PHONE_CREDENTIAL),
            false,
        )
        .expect("paired device authenticates remotely");
    assert_eq!(device_actor.kind, ActorKind::Device);
    assert_eq!(device_actor.device, ids::DEVICE_PHONE);

    daemon.shutdown();
}

#[tokio::test]
async fn agent_token_auth_scoping_and_revocation() {
    let dir = TempDir::new("agent-authz");
    let daemon = open_seeded(&dir);

    let worker_bearer = insert_agent_token(
        &daemon,
        "tok-w001",
        "agent-w001",
        "implementer",
        ids::MISSION_LIVE,
        1,
        1,
    )
    .await;
    let lead_bearer = insert_agent_token(
        &daemon,
        "tok-map-view",
        ids::AGENT_MAP_VIEW,
        "lead",
        ids::MISSION_LIVE,
        1,
        2,
    )
    .await;

    assert_eq!(
        daemon
            .authenticate_request(None, None, Some(&worker_bearer), PeerTransport::RemoteTcp)
            .await
            .expect_err("agent token rejected on remote TCP")
            .code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        daemon
            .authenticate_request(
                None,
                None,
                Some("akort-agent:tok-w001:0000000000000000"),
                PeerTransport::UnixSocket,
            )
            .await
            .expect_err("wrong mac rejected")
            .code(),
        tonic::Code::Unauthenticated
    );

    let worker = daemon
        .authenticate_request(None, None, Some(&worker_bearer), PeerTransport::UnixSocket)
        .await
        .expect("worker agent authenticates");
    assert!(matches!(
        worker.kind,
        ActorKind::Agent { ref agent_id, .. } if agent_id == "agent-w001"
    ));

    let lead = daemon
        .authenticate_request(None, None, Some(&lead_bearer), PeerTransport::UnixSocket)
        .await
        .expect("lead agent authenticates");

    assert_eq!(
        daemon
            .read_authorized(&worker, ReadScope::HostAdmin, |_| ())
            .await
            .expect_err("worker cannot read HostAdmin")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .read_authorized(
                &worker,
                ReadScope::Subtree {
                    root_id: ids::AGENT_COORDINATOR.into(),
                },
                |_| ()
            )
            .await
            .expect_err("implementer lacks subtree_read")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .read_authorized(
                &worker,
                ReadScope::Plan {
                    mission_id: Some(ids::MISSION_SEARCH.into()),
                    node_id: None,
                },
                |_| ()
            )
            .await
            .expect_err("cross-mission plan read denied")
            .code(),
        tonic::Code::PermissionDenied
    );
    daemon
        .read_authorized(
            &worker,
            ReadScope::Plan {
                mission_id: Some(ids::MISSION_LIVE.into()),
                node_id: None,
            },
            |s| s.tables.plan_nodes.len(),
        )
        .await
        .expect("same-mission plan read allowed");

    daemon
        .read_authorized(
            &lead,
            ReadScope::Subtree {
                root_id: ids::AGENT_ROUTE_REPLAY.into(),
            },
            |_| (),
        )
        .await
        .expect("lead can read own descendant subtree");
    assert_eq!(
        daemon
            .read_authorized(
                &lead,
                ReadScope::Subtree {
                    root_id: ids::AGENT_EVENTS.into(),
                },
                |_| ()
            )
            .await
            .expect_err("lead cannot read sibling subtree")
            .code(),
        tonic::Code::PermissionDenied
    );

    let meta_for = |actor: &Actor| {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                mission_id: Some(ids::MISSION_LIVE.into()),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: actor.device.clone(),
        })
    };

    assert_eq!(
        daemon
            .submit(
                &worker,
                v1::StopAllRequest {
                    meta: meta_for(&worker),
                    scope_ref: None,
                },
            )
            .await
            .expect_err("worker cannot StopAll")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &lead,
                v1::SetWatcherRequest {
                    meta: meta_for(&lead),
                    rule_ref: None,
                    action: Some(v1::WatcherAction::Disable as i32),
                },
            )
            .await
            .expect_err("lead cannot SetWatcher")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &worker,
                v1::AcquireLeaseRequest {
                    meta: meta_for(&worker),
                    resource_key: "compile".into(),
                    holder_id: ids::AGENT_COORDINATOR.into(),
                    slots: 1,
                    phase: None,
                    plan_node_id: String::new(),
                },
            )
            .await
            .expect_err("worker cannot acquire lease for another holder")
            .code(),
        tonic::Code::PermissionDenied
    );
    let lease_receipt = daemon
        .submit(
            &worker,
            v1::AcquireLeaseRequest {
                meta: meta_for(&worker),
                resource_key: "compile".into(),
                holder_id: "agent-w001".into(),
                slots: 1,
                phase: None,
                plan_node_id: String::new(),
            },
        )
        .await
        .expect("worker can acquire lease for itself");
    assert_eq!(
        lease_receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "UPDATE agent_tokens SET revoked = 1 WHERE token_id = 'tok-w001'",
                    [],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("revoke");

    assert_eq!(
        daemon
            .authenticate_request(None, None, Some(&worker_bearer), PeerTransport::UnixSocket)
            .await
            .expect_err("revoked token rejected on auth")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .read_authorized(
                &worker,
                ReadScope::Plan {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    node_id: None,
                },
                |_| ()
            )
            .await
            .expect_err("revoked token rejected on read_authorized")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &worker,
                v1::AcquireLeaseRequest {
                    meta: meta_for(&worker),
                    resource_key: "compile".into(),
                    holder_id: "agent-w001".into(),
                    slots: 1,
                    phase: None,
                    plan_node_id: String::new(),
                },
            )
            .await
            .expect_err("revoked token rejected on submit")
            .code(),
        tonic::Code::PermissionDenied
    );

    daemon.shutdown();
}

#[tokio::test]
async fn agent_claim_is_unavailable_while_its_session_is_not_admitting() {
    use crate::harness::session_store::HandleState;
    let dir = TempDir::new("agent-admission");
    let daemon = open_seeded(&dir);
    let (actor, _) = auth_agent(
        &daemon,
        "tok-admission",
        ids::AGENT_COORDINATOR,
        "root",
        ids::MISSION_LIVE,
    )
    .await;
    let request = v1::StageBatchRequest {
        meta: cmd_meta(&actor, live_target(), 0),
        batch_id: akort_proto::new_request_id(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: crate::staging::digest(b"claim"),
        chunk: b"claim".to_vec(),
        final_chunk: true,
    };
    crate::scheduler::tests::put_session(&daemon, ids::AGENT_COORDINATOR, HandleState::Warm).await;
    let committed = daemon
        .submit(&actor, request.clone())
        .await
        .expect("warm session admits the original request");
    assert_eq!(
        committed.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{committed:?}"
    );
    for state in [
        HandleState::Hibernating,
        HandleState::Resuming,
        HandleState::RecoveryHold,
    ] {
        crate::scheduler::tests::put_session(&daemon, ids::AGENT_COORDINATOR, state).await;
        let status = daemon
            .submit(&actor, request.clone())
            .await
            .expect_err("held session rejects the retry before replay");
        assert_eq!(status.code(), tonic::Code::Unavailable, "{state:?}");
    }
    crate::scheduler::tests::put_session(&daemon, ids::AGENT_COORDINATOR, HandleState::Warm).await;
    let replayed = daemon
        .submit(&actor, request)
        .await
        .expect("retry after warm replays");
    assert_eq!(replayed, committed);
    daemon.shutdown();
}
