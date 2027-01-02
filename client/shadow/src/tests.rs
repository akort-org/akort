//! The shadow client against its own world.

mod next_turn_route;
mod typed_answers;

use super::*;
use crate::atlas::{
    ACCOUNT_NORTH, AGENT_LOCATION_STREAM, ENV_LOCAL, HARNESS_CODEX, MISSION_LIVE, MODEL_GPT5,
    POOL_CODEX_ATLAS,
};

fn pause_request(
    request_id: &str,
    device_id: &str,
    owner_epoch: u64,
    expected_revision: u64,
) -> v1::PauseTreeRequest {
    v1::PauseTreeRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.to_owned(),
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.to_owned(),
                mission_id: Some(MISSION_LIVE.to_owned()),
                owner_epoch,
                ..Default::default()
            }),
            expected_revision,
            device_id: device_id.to_owned(),
        }),
    }
}

#[tokio::test]
async fn receipts_are_keyed_by_device_and_reject_cross_device_or_wildcard_lookup() {
    let (backend, _) = ShadowBackend::atlas();
    assert_eq!(
        backend.caller_device_id(),
        crate::identity::DEFAULT_DESKTOP_DEVICE_ID
    );
    let backend_a = backend.clone().with_device_id("device-a");
    let backend_b = backend.clone().with_device_id("device-b");
    let backend_c = backend.with_device_id("device-c");
    let req_id = uuid::Uuid::now_v7().to_string();

    // Spoofing another device's meta.device_id on command submission is rejected.
    let spoofed = backend_a
        .pause_tree(pause_request(&req_id, "device-b", 1, 1))
        .await;
    assert!(matches!(spoofed, Err(ClientError::Unauthorized(_))));

    let dev_a = backend_a
        .pause_tree(pause_request(&req_id, "device-a", 1, 1))
        .await
        .unwrap();
    let dev_b = backend_b
        .pause_tree(pause_request(&req_id, "device-b", 1, 2))
        .await
        .unwrap();
    assert_eq!(dev_a.client_request_id, req_id);
    assert_eq!(dev_b.client_request_id, req_id);

    let same = backend_a
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: "device-a".to_owned(),
            client_request_id: req_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        same.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(dev_a))
    );

    // Querying another device's receipts is rejected with Unauthorized.
    let cross_query = backend_c
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: "device-a".to_owned(),
            client_request_id: req_id.clone(),
        })
        .await;
    assert!(matches!(cross_query, Err(ClientError::Unauthorized(_))));

    // Querying own device for a request ID owned only by other devices returns Absent.
    let own_absent = backend_c
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: "device-c".to_owned(),
            client_request_id: req_id.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(
        own_absent.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));

    // Wildcard empty device_id lookup is rejected.
    let wildcard = backend_a
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: String::new(),
            client_request_id: req_id,
        })
        .await;
    assert!(matches!(wildcard, Err(ClientError::Unauthorized(_))));
}

#[tokio::test]
async fn set_account_status_receipt_reconciles_under_caller_device_id() {
    let (backend, _) = ShadowBackend::atlas();
    let req_id = uuid::Uuid::now_v7().to_string();
    let receipt = backend
        .set_account_status(v1::SetAccountStatusRequest {
            harness_id: HARNESS_CODEX.to_owned(),
            account_id: ACCOUNT_NORTH.to_owned(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
            drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            idempotency_key: req_id.clone(),
        })
        .await
        .unwrap();
    let lookup = backend
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
            client_request_id: req_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(receipt))
    );

    let empty_lookup = backend
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: String::new(),
            client_request_id: req_id,
        })
        .await;
    assert!(matches!(empty_lookup, Err(ClientError::Unauthorized(_))));
}

#[tokio::test]
async fn deferred_route_settlement_updates_only_originating_device_receipt() {
    let (backend, controls) = ShadowBackend::atlas();
    let device_a = backend.clone().with_device_id("device-a");
    let device_b = backend.with_device_id("device-b");
    let shared_req_id = uuid::Uuid::now_v7().to_string();

    // Device B records a distinct command under the same client_request_id.
    let dev_b_receipt = device_b
        .pause_tree(pause_request(&shared_req_id, "device-b", 1, 1))
        .await
        .unwrap();
    assert_eq!(
        dev_b_receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    // Ensure AGENT_LOCATION_STREAM is running so NextTurn queues a PendingRouteSwitch.
    {
        let mut world = controls.shared.world.lock();
        if let Some(rec) = world.agents.get_mut(AGENT_LOCATION_STREAM) {
            rec.agent.state = Some(v1::AgentState::Running as i32);
        }
    }
    let current_gen = controls
        .shared
        .world
        .lock()
        .pins
        .get(AGENT_LOCATION_STREAM)
        .map_or(0, |p| p.generation);

    // Device A submits a deferred NextTurn route switch with the same client_request_id.
    let dev_a_accepted = device_a
        .set_agent_route(v1::SetAgentRouteRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: shared_req_id.clone(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.to_owned(),
                    mission_id: Some(MISSION_LIVE.to_owned()),
                    entity_id: Some(AGENT_LOCATION_STREAM.to_owned()),
                    owner_epoch: 1,
                    ..Default::default()
                }),
                expected_revision: current_gen,
                device_id: "device-a".to_owned(),
            }),
            agent_id: AGENT_LOCATION_STREAM.to_owned(),
            target_route: Some(v1::RouteTarget {
                environment_id: ENV_LOCAL.to_owned(),
                harness_key: HARNESS_CODEX.to_owned(),
                model_key: MODEL_GPT5.to_owned(),
                pool_key: POOL_CODEX_ATLAS.to_owned(),
                effort_key: Some("high".to_owned()),
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
            target_account_key: None,
            context_policy: Some(v1::ContextPolicy::Keep as i32),
            apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
            expected_generation: current_gen,
        })
        .await
        .unwrap();
    assert_eq!(
        dev_a_accepted.phase,
        Some(v1::ReceiptPhase::Accepted as i32)
    );

    // Settle device A's deferred route switch by superseding it with a second NextTurn request.
    let supersede_req_id = uuid::Uuid::now_v7().to_string();
    let _ = device_a
        .set_agent_route(v1::SetAgentRouteRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: supersede_req_id,
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.to_owned(),
                    mission_id: Some(MISSION_LIVE.to_owned()),
                    entity_id: Some(AGENT_LOCATION_STREAM.to_owned()),
                    owner_epoch: 1,
                    ..Default::default()
                }),
                expected_revision: current_gen,
                device_id: "device-a".to_owned(),
            }),
            agent_id: AGENT_LOCATION_STREAM.to_owned(),
            target_route: Some(v1::RouteTarget {
                environment_id: ENV_LOCAL.to_owned(),
                harness_key: HARNESS_CODEX.to_owned(),
                model_key: MODEL_GPT5.to_owned(),
                pool_key: POOL_CODEX_ATLAS.to_owned(),
                effort_key: Some("medium".to_owned()),
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
            target_account_key: None,
            context_policy: Some(v1::ContextPolicy::Keep as i32),
            apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
            expected_generation: current_gen,
        })
        .await
        .unwrap();

    // Device A's receipt is now settled as Rejected; Device B's receipt is untouched.
    let dev_a_after = device_a
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: "device-a".to_owned(),
            client_request_id: shared_req_id.clone(),
        })
        .await
        .unwrap();
    let Some(v1::receipt_lookup::Lookup::Receipt(settled_a)) = dev_a_after.lookup else {
        panic!("expected device-a receipt");
    };
    assert_eq!(settled_a.phase, Some(v1::ReceiptPhase::Rejected as i32));

    let dev_b_after = device_b
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.to_owned(),
            device_id: "device-b".to_owned(),
            client_request_id: shared_req_id,
        })
        .await
        .unwrap();
    assert_eq!(
        dev_b_after.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(dev_b_receipt))
    );
}

#[tokio::test]
async fn retry_rejects_mismatched_digest_or_owner_epoch() {
    let (backend, _) = ShadowBackend::atlas();
    let backend = backend.with_device_id("device-a");
    let req_id = uuid::Uuid::now_v7().to_string();

    let first = backend
        .pause_tree(pause_request(&req_id, "device-a", 1, 1))
        .await
        .unwrap();
    let replay = backend
        .pause_tree(pause_request(&req_id, "device-a", 1, 1))
        .await
        .unwrap();
    assert_eq!(first, replay);

    let epoch_mismatch = backend
        .pause_tree(pause_request(&req_id, "device-a", 2, 1))
        .await
        .unwrap();
    assert_eq!(
        epoch_mismatch.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(
        epoch_mismatch.issue.and_then(|i| i.code),
        Some(v1::IssueCode::IdempotencyConflict as i32)
    );

    let digest_mismatch = backend
        .pause_tree(pause_request(&req_id, "device-a", 1, 99))
        .await
        .unwrap();
    assert_eq!(
        digest_mismatch.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(
        digest_mismatch.issue.and_then(|i| i.code),
        Some(v1::IssueCode::IdempotencyConflict as i32)
    );
}

#[tokio::test]
async fn onboarding_imports_seed_on_demand_and_commit_end_to_end() {
    let (backend, controls) = ShadowBackend::atlas();
    let empty = backend
        .list_imports(v1::ListImportsRequest::default())
        .await
        .unwrap();
    assert!(empty.rows.is_empty(), "atlas() starts with no imports");

    controls.seed_onboarding_imports();
    controls.seed_onboarding_imports();
    let manifests = backend
        .list_imports(v1::ListImportsRequest::default())
        .await
        .unwrap()
        .rows;
    assert_eq!(manifests.len(), 3);

    let mut thread_counts = BTreeMap::<String, usize>::new();
    for manifest in &manifests {
        let mref = manifest.r#ref.clone().unwrap();
        let items = backend
            .list_import_items(v1::ListImportItemsRequest {
                window: Some(v1::Window {
                    page: Some(v1::PageRequest {
                        page_size: 200,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                manifest_ref: Some(mref),
            })
            .await
            .unwrap()
            .rows;
        assert!(!items.is_empty());
        for item in &items {
            assert!(item.workspace_root.is_some());
            assert!(item.updated_at.is_some());
            if item.item_kind.as_deref() == Some("thread") {
                *thread_counts
                    .entry(item.workspace_root.clone().unwrap())
                    .or_default() += 1;
            }
        }
    }
    assert_eq!(thread_counts.get("~/projects/akort"), Some(&42));
    assert_eq!(thread_counts.get("~/projects/akort-design"), Some(&28));
    assert_eq!(thread_counts.get("~/projects/sunrise"), Some(&19));
    assert_eq!(thread_counts.get("~/projects/vortex-web"), Some(&14));
    assert_eq!(thread_counts.get("~/projects/openwa"), Some(&6));
    assert_eq!(thread_counts.get("~/projects/kabinet-erp"), Some(&9));
    assert!(thread_counts.contains_key("~/projects/trendruum-go"));
    assert!(thread_counts.contains_key("~/projects/legacy-cli"));

    let codex_ref = manifests
        .iter()
        .find(|m| m.r#ref.as_ref().map(|r| r.id.as_str()) == Some(atlas::IMPORT_SHADOW_CODEX))
        .and_then(|m| m.r#ref.clone())
        .unwrap();
    let staged = backend
        .stage_import(v1::StageImportRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: uuid::Uuid::now_v7().to_string(),
                device_id: "desktop-local".into(),
                target: Some(v1::Target::default()),
                expected_revision: codex_ref.revision,
            }),
            manifest_ref: Some(codex_ref),
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            selected_item_ids: vec![
                format!("{}:000000", atlas::IMPORT_SHADOW_CODEX),
                format!("{}:000001", atlas::IMPORT_SHADOW_CODEX),
            ],
        })
        .await
        .unwrap();
    assert_eq!(staged.phase, Some(v1::ReceiptPhase::Completed as i32));
    let staged_ref = staged.result.unwrap();
    let committed = backend
        .commit_import(v1::CommitImportRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: uuid::Uuid::now_v7().to_string(),
                device_id: "desktop-local".into(),
                target: Some(v1::Target::default()),
                expected_revision: staged_ref.revision,
            }),
            manifest_ref: Some(staged_ref),
        })
        .await
        .unwrap();
    assert_eq!(committed.phase, Some(v1::ReceiptPhase::Completed as i32));
}
