use super::*;

#[tokio::test]
async fn get_receipt_rejects_cross_device_access() {
    let dir = TempDir::new("receipt-cross-device");
    let daemon = open_seeded(&dir);

    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let pixel = Actor::device("principal-owner", "device-pixel");
    let req_id = akort_proto::new_request_id();
    let receipt = daemon
        .submit(
            &phone,
            v1::AcquireLeaseRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: req_id.clone(),
                    target: Some(v1::Target {
                        environment_id: ids::ENV_LOCAL.into(),
                        ..Default::default()
                    }),
                    expected_revision: 0,
                    device_id: ids::DEVICE_PHONE.into(),
                }),
                resource_key: "compile".into(),
                holder_id: "holder-phone".into(),
                slots: 1,
                phase: None,
                plan_node_id: String::new(),
            },
        )
        .await
        .expect("phone submit");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));

    let own = daemon
        .get_receipt(
            &phone,
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: ids::DEVICE_PHONE.into(),
                client_request_id: req_id.clone(),
            },
        )
        .await
        .expect("phone reads own receipt");
    assert!(matches!(
        own.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(_))
    ));

    let cross = daemon
        .get_receipt(
            &pixel,
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: ids::DEVICE_PHONE.into(),
                client_request_id: req_id.clone(),
            },
        )
        .await
        .expect_err("pixel cannot query phone device_id");
    assert_eq!(cross.code(), tonic::Code::PermissionDenied);

    let absent = daemon
        .get_receipt(
            &pixel,
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: "device-pixel".into(),
                client_request_id: req_id,
            },
        )
        .await
        .expect("pixel gets absent for phone's request_id");
    assert!(matches!(
        absent.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));

    daemon.shutdown();
}

#[tokio::test]
async fn exact_token_id_revalidated_before_replay_and_on_get_receipt() {
    let dir = TempDir::new("exact-token-replay");
    let daemon = open_seeded(&dir);

    let (worker_a, _) = auth_agent(
        &daemon,
        "tok-same-a",
        "agent-w001",
        "implementer",
        ids::MISSION_LIVE,
    )
    .await;
    let (worker_b, _) = auth_agent(
        &daemon,
        "tok-same-b",
        "agent-w001",
        "implementer",
        ids::MISSION_LIVE,
    )
    .await;
    assert!(matches!(
        worker_a.kind,
        ActorKind::Agent { ref token_id, .. } if token_id == "tok-same-a"
    ));

    let req_a = v1::AcquireLeaseRequest {
        meta: cmd_meta(&worker_a, live_target(), 0),
        resource_key: "compile".into(),
        holder_id: "agent-w001".into(),
        slots: 1,
        phase: None,
        plan_node_id: String::new(),
    };
    let rid_a = req_a.meta.as_ref().unwrap().client_request_id.clone();
    let receipt_a = daemon
        .submit(&worker_a, req_a.clone())
        .await
        .expect("worker_a initial submit");
    assert_eq!(receipt_a.phase, Some(v1::ReceiptPhase::Completed as i32));

    let replayed_while_active = daemon
        .submit(&worker_a, req_a.clone())
        .await
        .expect("active worker_a replays own receipt");
    assert_eq!(replayed_while_active, receipt_a);

    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "UPDATE agent_tokens SET revoked = 1 WHERE token_id = 'tok-same-a'",
                    [],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("revoke tok-same-a only");

    assert_eq!(
        daemon
            .submit(&worker_a, req_a)
            .await
            .expect_err("revoked tok-same-a blocked BEFORE receipt replay even with active sibling tok-same-b")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .get_receipt(
                &worker_a,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: worker_a.device.clone(),
                    client_request_id: rid_a.clone(),
                },
            )
            .await
            .expect_err("revoked tok-same-a blocked on get_receipt")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .read_authorized(
                &worker_a,
                ReadScope::Plan {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    node_id: None,
                },
                |_| (),
            )
            .await
            .expect_err("revoked tok-same-a blocked on read_authorized")
            .code(),
        tonic::Code::PermissionDenied
    );

    let req_b = v1::AcquireLeaseRequest {
        meta: cmd_meta(&worker_b, live_target(), 0),
        resource_key: "compile".into(),
        holder_id: "agent-w001".into(),
        slots: 1,
        phase: None,
        plan_node_id: String::new(),
    };
    let rid_b = req_b.meta.as_ref().unwrap().client_request_id.clone();
    daemon
        .submit(&worker_b, req_b.clone())
        .await
        .expect("active sibling tok-same-b still works");
    daemon
        .get_receipt(
            &worker_b,
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: worker_b.device.clone(),
                client_request_id: rid_b.clone(),
            },
        )
        .await
        .expect("active sibling tok-same-b reads receipt");

    daemon
        .host(|tx| {
            tx.internal()
                .missions
                .get_mut(ids::MISSION_LIVE)
                .expect("mission")
                .owner_epoch = 2;
            Ok(())
        })
        .await
        .expect("host")
        .expect("bump owner_epoch");

    assert_eq!(
        daemon
            .get_receipt(
                &worker_b,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: worker_b.device.clone(),
                    client_request_id: rid_b.clone(),
                },
            )
            .await
            .expect_err("stale owner_epoch blocked on get_receipt")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(&worker_b, req_b.clone())
            .await
            .expect_err("stale owner_epoch blocked before receipt replay")
            .code(),
        tonic::Code::PermissionDenied
    );

    daemon
        .host(|tx| {
            tx.internal()
                .missions
                .get_mut(ids::MISSION_LIVE)
                .expect("mission")
                .owner_epoch = 1;
            let mut pin = tx.get::<v1::Pin>("agent-w001").cloned().expect("pin");
            pin.generation += 1;
            tx.put(pin);
            Ok(())
        })
        .await
        .expect("host")
        .expect("bump pin_generation");

    assert_eq!(
        daemon
            .get_receipt(
                &worker_b,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: worker_b.device.clone(),
                    client_request_id: rid_b,
                },
            )
            .await
            .expect_err("stale pin_generation blocked on get_receipt")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(&worker_b, req_b)
            .await
            .expect_err("stale pin_generation blocked before receipt replay")
            .code(),
        tonic::Code::PermissionDenied
    );

    daemon.shutdown();
}

#[tokio::test]
async fn empty_device_id_rejected_on_submit_and_get_receipt() {
    let dir = TempDir::new("empty-device-id");
    let daemon = open_seeded(&dir);

    let owner = Actor::owner();
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let (worker, _) = auth_agent(
        &daemon,
        "tok-empty-dev",
        "agent-w001",
        "implementer",
        ids::MISSION_LIVE,
    )
    .await;

    for actor in [&owner, &phone, &worker] {
        let submit_err = daemon
            .submit(
                actor,
                v1::AcquireLeaseRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: akort_proto::new_request_id(),
                        target: Some(live_target()),
                        expected_revision: 0,
                        device_id: String::new(),
                    }),
                    resource_key: "compile".into(),
                    holder_id: "agent-w001".into(),
                    slots: 1,
                    phase: None,
                    plan_node_id: String::new(),
                },
            )
            .await
            .expect_err("empty meta.device_id rejected on submit");
        assert_eq!(submit_err.code(), tonic::Code::InvalidArgument);

        let receipt_err = daemon
            .get_receipt(
                actor,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: String::new(),
                    client_request_id: akort_proto::new_request_id(),
                },
            )
            .await
            .expect_err("empty query.device_id rejected on get_receipt");
        assert_eq!(receipt_err.code(), tonic::Code::InvalidArgument);
    }

    daemon.shutdown();
}
