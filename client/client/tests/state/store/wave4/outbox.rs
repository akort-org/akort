use super::*;

#[tokio::test]
async fn frozen_fetch_artifact_streams_without_touching_the_snapshot() {
    let (client, state) = mock_with_state();
    state.responses.lock().fetch_artifact = Some(vec![
        v1::ArtifactChunk {
            offset: 0,
            data: b"hello".to_vec(),
            final_chunk: false,
            total_bytes: 10,
            sha256: digest(),
        },
        v1::ArtifactChunk {
            offset: 5,
            data: b"world".to_vec(),
            final_chunk: true,
            total_bytes: 10,
            sha256: digest(),
        },
    ]);
    let store = AkortStore::new(client, scope());
    let before = store.snapshot();

    let mut stream = store
        .fetch_artifact(target(), "artifact-1", &digest(), 0)
        .await
        .unwrap();
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk.unwrap());
    }
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].data, b"hello");
    assert!(!chunks[0].final_chunk);
    assert_eq!(chunks[1].data, b"world");
    assert!(chunks[1].final_chunk);
    assert_eq!(state.fetch_calls.load(Ordering::SeqCst), 1);
    let request: v1::FetchArtifactRequest = last_decoded(&state, "fetch_artifact");
    assert_eq!(request.artifact_id, "artifact-1");
    assert_eq!(request.expected_sha256, digest());
    assert_eq!(request.offset, 0);
    assert_eq!(request.target.unwrap().environment_id, ENV_LOCAL);
    assert!(
        matches!(
            store
                .fetch_artifact(target(), "artifact-1", &digest(), 7)
                .await,
            Err(ClientError::InvalidArgument(_))
        ),
        "offset resume is not served"
    );
    assert!(Arc::ptr_eq(&before, &store.snapshot()));
    assert!(store.snapshot().transcript.is_empty());
    assert!(store.snapshot().design_artifacts.is_empty());

    assert!(matches!(
        store.fetch_artifact(target(), "", &digest(), 0).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.fetch_artifact(target(), "artifact-1", "bad", 0).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert_eq!(
        state.fetch_calls.load(Ordering::SeqCst),
        1,
        "invalid builders reject before transport"
    );
    store.close();
}

#[tokio::test]
async fn outbox_intents_round_trip_and_settle_without_leaking_pending() {
    let (client, state) = mock_with_state();
    let storage = RecordingStorage::default();
    let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));

    let source = account_source("src-1", 1, 0);
    let (release_tx, release_rx) = oneshot::channel();
    *state.hold_next.lock() = Some(release_rx);
    let task = {
        let store = store.clone();
        let source = source.clone();
        tokio::spawn(async move { store.add_account_source(source).await })
    };
    until(&store, |s| {
        s.pending.values().any(|p| {
            p.method == "add_account_source" && p.phase == akort_client::PendingPhase::Sending
        })
    })
    .await;
    release_tx.send(()).unwrap();
    let receipt = task.await.unwrap().unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    until(&store, |s| s.pending.is_empty()).await;

    let recorded = storage.intents.lock().clone();
    let intent = recorded
        .iter()
        .find(|intent| intent.method == "add_account_source")
        .expect("add_account_source intent");
    match Command::decode(&intent.method, &intent.payload).expect("roundtrip") {
        Command::AddAccountSource(request) => {
            let meta = request.meta.unwrap();
            assert_eq!(meta.client_request_id, intent.client_request_id);
            assert_eq!(meta.device_id, DEVICE);
            assert_eq!(meta.target.unwrap().environment_id, ENV_LOCAL);
            assert_eq!(request.source.unwrap(), source);
        }
        other => panic!("unexpected command {other:?}"),
    }
    assert!(storage.inner.state(&scope()).intents.is_empty());

    let (release_tx, release_rx) = oneshot::channel();
    *state.hold_next.lock() = Some(release_rx);
    let task = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .apply_update(
                    "1.1.0",
                    Some(v1::UpdateApplyTarget::Daemon),
                    Some(v1::UpdateDrainMode::WaitActiveTurns),
                    Some(30),
                )
                .await
        })
    };
    until(&store, |s| {
        s.pending.values().any(|p| p.method == "apply_update")
    })
    .await;
    release_tx.send(()).unwrap();
    let receipt = task.await.unwrap().unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    until(&store, |s| s.pending.is_empty()).await;
    let recorded = storage.intents.lock().clone();
    let intent = recorded
        .iter()
        .find(|intent| intent.method == "apply_update")
        .expect("apply_update intent");
    match Command::decode(&intent.method, &intent.payload).expect("roundtrip") {
        Command::ApplyUpdate(request) => {
            assert_eq!(request.version, "1.1.0");
            assert_eq!(
                request.apply_target,
                Some(v1::UpdateApplyTarget::Daemon as i32)
            );
            assert_eq!(
                request.drain_mode,
                Some(v1::UpdateDrainMode::WaitActiveTurns as i32)
            );
            assert_eq!(request.grace_secs, Some(30));
            assert_eq!(
                request.meta.unwrap().client_request_id,
                intent.client_request_id
            );
        }
        other => panic!("unexpected command {other:?}"),
    }
    assert!(storage.inner.state(&scope()).intents.is_empty());

    let (release_tx, release_rx) = oneshot::channel();
    *state.hold_next.lock() = Some(release_rx);
    let task = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .create_thread_read_grant(
                    THREAD_COORDINATOR,
                    "agent-a",
                    v1::ThreadReadGranteeKind::Agent,
                )
                .await
        })
    };
    until(&store, |s| {
        s.pending
            .values()
            .any(|p| p.method == "create_thread_read_grant")
    })
    .await;
    release_tx.send(()).unwrap();
    let receipt = task.await.unwrap().unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    until(&store, |s| s.pending.is_empty()).await;
    let recorded = storage.intents.lock().clone();
    let intent = recorded
        .iter()
        .find(|intent| intent.method == "create_thread_read_grant")
        .expect("create_thread_read_grant intent");
    match Command::decode(&intent.method, &intent.payload).expect("roundtrip") {
        Command::CreateThreadReadGrant(request) => {
            assert_eq!(request.thread_id, THREAD_COORDINATOR);
            assert_eq!(request.grantee_id, "agent-a");
            assert_eq!(
                request.grantee_kind,
                Some(v1::ThreadReadGranteeKind::Agent as i32)
            );
            let meta = request.meta.unwrap();
            assert_eq!(
                meta.target.unwrap().thread_id.as_deref(),
                Some(THREAD_COORDINATOR)
            );
        }
        other => panic!("unexpected command {other:?}"),
    }
    assert!(storage.inner.state(&scope()).intents.is_empty());
    assert!(store.snapshot().pending.is_empty());
}

#[tokio::test]
async fn invalid_wave4_builders_fail_before_storage_and_transport() {
    let (client, state) = mock_with_state();
    let storage = RecordingStorage::default();
    let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));

    let mut bad_source = account_source("src-1", 1, 0);
    bad_source.harness_key = "nope".into();
    assert!(matches!(
        store.add_account_source(bad_source).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .update_account_source(account_source("src-1", 0, 0))
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.reorder_account_sources("claude", vec![]).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .reorder_account_sources("claude", vec!["a".into(), "a".into()])
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.remove_account_source(" ").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.model_approval_policy("", MODEL_GPT5).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .approve_model(
                "req-1",
                v1::ModelApprovalBinding {
                    route_spec: String::new(),
                    ..model_binding()
                },
            )
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.deny_model("").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .answer_browser_origin_approval("", v1::ApprovalDecision::Deny)
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .create_thread_read_grant(THREAD_COORDINATOR, "", v1::ThreadReadGranteeKind::Agent)
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.revoke_thread_read_grant("").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.adopt_agent(NODE_MAP_VIEW, "").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .update_scope(
                AGENT_MAP_VIEW,
                MISSION_LIVE,
                1,
                v1::LeadScopePatch {
                    plan_node_id: Some(NODE_MAP_VIEW.into()),
                    clear_plan_node_id: true,
                    ..Default::default()
                },
            )
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .open_wave(AGENT_MAP_VIEW, "wave-x", None, Some(0), None)
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.seal_wave("", 1).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.notify_watcher_parent("w", 1, "", "k", None).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.declare_resource("gpu", 0).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .mark_done_with_attestation(
                NODE_MAP_VIEW,
                v1::LaneAttestation {
                    head_sha: "not-a-sha".into(),
                    ..Default::default()
                },
            )
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .attach_design_path(NODE_MAP_VIEW, "ui/flow.json", &digest())
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .attach_design_external(NODE_MAP_VIEW, "", &digest())
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.approve_design(NODE_MAP_VIEW, 1, 0, &digest()).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.revise_design(NODE_MAP_VIEW, 1, 0, "fix").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .waive_design_gate(NODE_MAP_VIEW, 1, &"r".repeat(1_025))
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.bind_tab(v1::BrowserTabBinding::default()).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.unbind_tab("").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.revoke_bridge_token("").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.check_for_update(Some(String::new())).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.stage_update(" ").await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.apply_update("", None, None, None).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.preview_import(v1::Ref::default()).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store
            .stage_import(v1::Ref::default(), v1::DuplicatePolicy::Skip)
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.commit_import(v1::Ref::default()).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.cancel_import(v1::Ref::default()).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.remove_import(v1::Ref::default(), 1).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.generate_guide(PR_248, "bad").await,
        Err(ClientError::InvalidArgument(_))
    ));

    assert!(
        state.calls.lock().is_empty(),
        "no builder failure reached transport: {:?}",
        state
            .calls
            .lock()
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(storage.inner.commit_count(), 0);
    assert!(storage.intents.lock().is_empty());
    assert!(store.snapshot().pending.is_empty());
    assert_eq!(
        store.snapshot().rejected_malformed_events,
        0,
        "no malformed rows were touched"
    );
}
