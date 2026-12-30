use std::collections::BTreeSet;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use akort_client::shadow::atlas::*;
use akort_client::{
    AppliedCursor, BackendMode, DeviceScope, DeviceStorage, GrpcAuth, LocalBatch, PendingIntent,
    ScenarioInput, connect_with_auth,
};
use akort_mobile_ffi::{
    MobileAccountDrainPolicy, MobileAccountLifecycleStatus, MobileApprovalDecision,
    MobileBackendMode, MobileConnectionState, MobileDeviceStorage, MobileError, MobileReceiptPhase,
    MobileRequestAnswer, MobileSession, MobileSteerMethod, new_request_id,
};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(5);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("akort-mobile-ffi-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "principal-mobile".to_owned(),
        device_id: "device-outbox-test".to_owned(),
    }
}

/// A thread belongs to a mission only once the agents of its tree are loaded.
fn load_agents(session: &Arc<MobileSession>) {
    session.open_mission_tree(MISSION_LIVE.to_owned(), AGENT_COORDINATOR.to_owned());
    session
        .wait_until(
            |s| s.agents.iter().any(|agent| agent.id == AGENT_COORDINATOR),
            TIMEOUT,
        )
        .unwrap();
}

#[test]
fn offline_queue_persists_across_session_recreation_with_single_idempotent_delivery() {
    let dir = TempDir::new();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let connected = rt
        .block_on(connect_with_auth(
            BackendMode::Shadow,
            Some(GrpcAuth::new("principal-mobile", "device-outbox-test", "")),
        ))
        .unwrap();
    let controls = connected.shadow.clone().unwrap();

    let storage1 = Arc::new(MobileDeviceStorage::file_backed(dir.path()).unwrap());
    let session1 =
        MobileSession::from_connected(connected.clone(), scope(), storage1, 200).unwrap();
    session1
        .wait_until(
            |s| s.connection == MobileConnectionState::Live && !s.missions.is_empty(),
            TIMEOUT,
        )
        .unwrap();
    load_agents(&session1);

    session1.set_offline(true);
    let pending_receipt = session1
        .queue_message_fenced(
            ENV_LOCAL.to_owned(),
            THREAD_COORDINATOR.to_owned(),
            "Verify offline queue survives restart".to_owned(),
            new_request_id(),
        )
        .unwrap();
    assert_eq!(pending_receipt.phase, MobileReceiptPhase::PendingOffline);
    let parsed = Uuid::parse_str(&pending_receipt.client_request_id).unwrap();
    assert_eq!(parsed.get_version_num(), 7);
    assert_eq!(
        session1.storage().offline_pending_count(session1.scope()),
        1
    );
    assert_eq!(controls.dispatch_count("send"), 0);

    // Simulate process restart by closing and dropping Session 1.
    session1.close();
    drop(session1);

    // Recreate Session 2 with a fresh MobileDeviceStorage reading the same directory.
    let storage2 = Arc::new(MobileDeviceStorage::file_backed(dir.path()).unwrap());
    let session2 =
        MobileSession::from_connected(connected.clone(), scope(), storage2, 200).unwrap();
    session2
        .wait_until(
            |s| s.connection == MobileConnectionState::Live && !s.missions.is_empty(),
            TIMEOUT,
        )
        .unwrap();
    load_agents(&session2);

    assert_eq!(
        session2.storage().offline_pending_count(session2.scope()),
        1
    );
    let snap2 = session2.snapshot();
    assert_eq!(snap2.outbox.len(), 1);
    assert_eq!(
        snap2.outbox[0].client_request_id,
        pending_receipt.client_request_id
    );

    let flushed = session2.flush_outbox().unwrap();
    assert_eq!(flushed.len(), 1);
    assert_eq!(
        flushed[0].client_request_id,
        pending_receipt.client_request_id
    );
    assert_eq!(flushed[0].phase, MobileReceiptPhase::Completed);
    assert_eq!(
        session2.storage().offline_pending_count(session2.scope()),
        0
    );
    assert_eq!(controls.dispatch_count("send"), 1);

    // Flushing again produces zero duplicate receipts or dispatches.
    let second_flush = session2.flush_outbox().unwrap();
    assert!(second_flush.is_empty());
    assert_eq!(controls.dispatch_count("send"), 1);

    // Verify lost reply during online queue submission reconciles without duplicate dispatch.
    rt.block_on(controls.inject(ScenarioInput::LoseNextReply))
        .unwrap();
    let online_receipt = session2
        .queue_message_fenced(
            ENV_LOCAL.to_owned(),
            THREAD_COORDINATOR.to_owned(),
            "Lost reply check".to_owned(),
            new_request_id(),
        )
        .unwrap();
    assert_eq!(online_receipt.phase, MobileReceiptPhase::Completed);
    assert_eq!(controls.dispatch_count("send"), 2);

    session2.close();
}

#[test]
fn offline_approvals_steers_and_unsafe_mutations_are_explicitly_rejected() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let connected = rt
        .block_on(connect_with_auth(
            BackendMode::Shadow,
            Some(GrpcAuth::new("principal-mobile", "device-outbox-test", "")),
        ))
        .unwrap();
    let session = MobileSession::from_connected(
        connected,
        scope(),
        Arc::new(MobileDeviceStorage::in_memory()),
        200,
    )
    .unwrap();
    session
        .wait_until(|s| s.connection == MobileConnectionState::Live, TIMEOUT)
        .unwrap();

    session.set_offline(true);

    let approval_err = session
        .answer_request(
            REQUEST_REFRESH.to_owned(),
            MobileRequestAnswer::Approval {
                decision: MobileApprovalDecision::AllowOnce,
            },
        )
        .unwrap_err();
    assert!(matches!(
        approval_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let steer_err = session
        .steer_agent(
            AGENT_MAP_VIEW.to_owned(),
            "turn-1".to_owned(),
            MobileSteerMethod::SendNow,
            Some("change course".to_owned()),
            None,
        )
        .unwrap_err();
    assert!(matches!(
        steer_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let send_err = session
        .send_message(
            ENV_LOCAL.to_owned(),
            THREAD_COORDINATOR.to_owned(),
            "send now".to_owned(),
        )
        .unwrap_err();
    assert!(matches!(
        send_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let stop_err = session
        .stop_agent(AGENT_MAP_VIEW.to_owned(), "turn-1".to_owned())
        .unwrap_err();
    assert!(matches!(
        stop_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let pause_err = session.pause_tree(MISSION_LIVE.to_owned()).unwrap_err();
    assert!(matches!(
        pause_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let account_err = session
        .set_account_status(
            HARNESS_CODEX.to_owned(),
            ACCOUNT_NORTH.to_owned(),
            MobileAccountLifecycleStatus::Draining,
            MobileAccountDrainPolicy::KeepPins,
        )
        .unwrap_err();
    assert!(matches!(
        account_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let flush_err = session.flush_outbox().unwrap_err();
    assert!(matches!(
        flush_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
    session.close();
}

#[test]
fn concurrent_outbox_and_storage_commits_preserve_every_entry_and_cursor() {
    let dir = TempDir::new();
    let storage = Arc::new(MobileDeviceStorage::file_backed(dir.path()).unwrap());
    let test_scope = scope();

    let queue_threads = 4usize;
    let queue_per_thread = 25usize;
    let commit_threads = 4usize;
    let commit_per_thread = 25usize;
    let barrier = Arc::new(Barrier::new(queue_threads + commit_threads));

    let mut handles = Vec::new();
    for t in 0..queue_threads {
        let storage = storage.clone();
        let scope = test_scope.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for i in 0..queue_per_thread {
                storage
                    .enqueue_offline_queue_fenced(
                        &scope,
                        THREAD_COORDINATOR,
                        &format!("queued-{t}-{i}"),
                        0,
                        0,
                    )
                    .unwrap();
            }
        }));
    }

    for t in 0..commit_threads {
        let storage = storage.clone();
        let scope = test_scope.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            barrier.wait();
            for i in 0..commit_per_thread {
                let batch = LocalBatch {
                    scope: scope.clone(),
                    put_cursors: vec![AppliedCursor {
                        interest_id: format!("interest-{t}-{i}"),
                        stream_epoch: "epoch-1".to_owned(),
                        cursor: (t * 1000 + i) as u64,
                    }],
                    put_intents: vec![PendingIntent {
                        client_request_id: format!("intent-{t}-{i}"),
                        method: "send".to_owned(),
                        payload: vec![t as u8, i as u8],
                    }],
                    remove_intents: Vec::new(),
                    setup_skipped: None,
                };
                rt.block_on(storage.commit(batch)).unwrap();
            }
        }));
    }

    for handle in handles {
        handle.join().unwrap();
    }

    let expected_entries = queue_threads * queue_per_thread;
    let expected_commits = commit_threads * commit_per_thread;

    let reloaded = MobileDeviceStorage::file_backed(dir.path()).unwrap();
    let queued = reloaded.list_offline_queue(&test_scope).unwrap();
    assert_eq!(queued.len(), expected_entries);
    let bodies: BTreeSet<String> = queued.into_iter().map(|e| e.body).collect();
    assert_eq!(bodies.len(), expected_entries);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let state = rt.block_on(reloaded.load(test_scope)).unwrap();
    assert_eq!(state.cursors.len(), expected_commits);
    assert_eq!(state.intents.len(), expected_commits);
    for t in 0..commit_threads {
        for i in 0..commit_per_thread {
            let cursor = state
                .cursors
                .get(&format!("interest-{t}-{i}"))
                .expect("cursor must not be lost");
            assert_eq!(cursor.cursor, (t * 1000 + i) as u64);
            assert!(state.intents.contains_key(&format!("intent-{t}-{i}")));
        }
    }
}

#[test]
fn disconnected_grpc_connection_forbids_unsafe_mutations_without_explicit_offline_flag() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let session = MobileSession::connect(
        MobileBackendMode::Grpc {
            endpoint: format!("grpc://127.0.0.1:{port}"),
        },
        ENV_LOCAL.to_owned(),
        "principal-mobile".to_owned(),
        "device-grpc-disconnected".to_owned(),
        None,
    )
    .unwrap();

    let snap = session
        .wait_until(
            |s| matches!(s.connection, MobileConnectionState::Reconnecting { .. }),
            TIMEOUT,
        )
        .unwrap();
    assert!(snap.is_offline);
    assert!(session.is_offline());

    let approval_err = session
        .answer_request(
            REQUEST_REFRESH.to_owned(),
            MobileRequestAnswer::Approval {
                decision: MobileApprovalDecision::AllowOnce,
            },
        )
        .unwrap_err();
    assert!(matches!(
        approval_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let steer_err = session
        .steer_agent(
            AGENT_MAP_VIEW.to_owned(),
            "turn-1".to_owned(),
            MobileSteerMethod::SendNow,
            Some("change course".to_owned()),
            None,
        )
        .unwrap_err();
    assert!(matches!(
        steer_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let send_err = session
        .send_message(
            ENV_LOCAL.to_owned(),
            THREAD_COORDINATOR.to_owned(),
            "send now".to_owned(),
        )
        .unwrap_err();
    assert!(matches!(
        send_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let stop_err = session
        .stop_agent(AGENT_MAP_VIEW.to_owned(), "turn-1".to_owned())
        .unwrap_err();
    assert!(matches!(
        stop_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let pause_err = session.pause_tree(MISSION_LIVE.to_owned()).unwrap_err();
    assert!(matches!(
        pause_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let account_err = session
        .set_account_status(
            HARNESS_CODEX.to_owned(),
            ACCOUNT_NORTH.to_owned(),
            MobileAccountLifecycleStatus::Draining,
            MobileAccountDrainPolicy::KeepPins,
        )
        .unwrap_err();
    assert!(matches!(
        account_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let flush_err = session.flush_outbox().unwrap_err();
    assert!(matches!(
        flush_err,
        MobileError::OfflineActionForbidden { .. }
    ));

    let refused = session.queue_message_fenced(
        ENV_LOCAL.to_owned(),
        THREAD_COORDINATOR.to_owned(),
        "Written before the mission was ever loaded".to_owned(),
        new_request_id(),
    );
    assert!(matches!(refused, Err(MobileError::NotFound { .. })));
    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);

    session.close();
}
