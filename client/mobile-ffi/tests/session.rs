use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::*;
use akort_client::{BackendMode, DeviceScope, ScenarioInput, connect};
use akort_mobile_ffi::{
    MobileAccountDrainPolicy, MobileAccountLifecycleStatus, MobileAgentState, MobileBackendMode,
    MobileConnectionState, MobileDeviceStorage, MobileError, MobileObserver, MobileReceiptPhase,
    MobileRecoveryBatch, MobileRecoveryLeadOutcome, MobileRecoveryOutcomeStatus,
    MobileRequestAnswer, MobileResumeAllResult, MobileSession, MobileSnapshot,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn test_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "principal-mobile".to_owned(),
        device_id: "device-ios-test".to_owned(),
    }
}

fn shadow_session(max_rows: usize) -> Arc<MobileSession> {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let connected = rt.block_on(connect(BackendMode::Shadow)).unwrap();
    drop(rt);
    let session = MobileSession::from_connected(
        connected,
        test_scope(),
        Arc::new(MobileDeviceStorage::in_memory()),
        max_rows,
    )
    .unwrap();
    session
        .wait_until(
            |s| s.connection == MobileConnectionState::Live && !s.missions.is_empty(),
            TIMEOUT,
        )
        .unwrap();
    session
}

struct RecordingObserver {
    tx: std::sync::mpsc::Sender<MobileSnapshot>,
    count: Arc<AtomicUsize>,
}

impl MobileObserver for RecordingObserver {
    fn on_snapshot(&self, snapshot: MobileSnapshot) {
        self.count.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send(snapshot);
    }
}

struct ClosingObserver {
    session: Arc<MobileSession>,
    count: Arc<AtomicUsize>,
}

impl MobileObserver for ClosingObserver {
    fn on_snapshot(&self, _snapshot: MobileSnapshot) {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.session.close();
    }
}

#[test]
fn bounded_snapshot_delivery_and_depth_clamping() {
    let session = shadow_session(20);
    session.open_mission_tree(MISSION_LIVE.to_owned(), AGENT_COORDINATOR.to_owned());

    let snap = session
        .wait_until(|s| !s.agents.is_empty(), TIMEOUT)
        .unwrap();
    assert_eq!(snap.agents.len(), 20);
    assert!(snap.truncated);
    assert!(snap.agents.iter().all(|a| a.depth <= 4));

    let controls = session.shadow_controls().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(controls.inject(ScenarioInput::LinkDown {
        agent_ids: vec![AGENT_MAP_VIEW.to_owned()],
    }))
    .unwrap();

    let updated = session
        .wait_until(
            |s| {
                s.agents
                    .iter()
                    .any(|a| a.id == AGENT_MAP_VIEW && a.overlay.is_some())
            },
            TIMEOUT,
        )
        .unwrap();
    let map_view = updated
        .agents
        .iter()
        .find(|a| a.id == AGENT_MAP_VIEW)
        .unwrap();
    assert!(matches!(
        map_view.state,
        MobileAgentState::Running | MobileAgentState::Waiting | MobileAgentState::Queued
    ));
    assert!(map_view.overlay.is_some());

    session.close();
}

#[test]
fn observer_receives_updates_and_stops_cleanly_on_close() {
    let session = shadow_session(200);
    let (tx, rx) = std::sync::mpsc::channel();
    let count = Arc::new(AtomicUsize::new(0));
    let _sub_id = session
        .subscribe(Box::new(RecordingObserver {
            tx: tx.clone(),
            count: count.clone(),
        }))
        .unwrap();

    let first = rx.recv_timeout(TIMEOUT).unwrap();
    assert!(!first.is_offline);

    session.set_offline(true);
    let mut saw_offline = false;
    let deadline = std::time::Instant::now() + TIMEOUT;
    while let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) {
        if let Ok(snap) = rx.recv_timeout(rem)
            && snap.is_offline
        {
            saw_offline = true;
            break;
        }
    }
    assert!(saw_offline);

    session.close();
    while rx.try_recv().is_ok() {}
    let count_at_close = count.load(Ordering::SeqCst);

    // Mutate after close and verify zero stale emissions.
    session.set_offline(false);
    session.set_draft(THREAD_COORDINATOR.to_owned(), "after close".to_owned());
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    assert_eq!(count.load(Ordering::SeqCst), count_at_close);

    let err = session
        .subscribe(Box::new(RecordingObserver { tx, count }))
        .unwrap_err();
    assert_eq!(err, MobileError::Closed);
}

#[test]
fn reentrant_close_inside_observer_callback_does_not_deadlock() {
    let session = shadow_session(200);
    let count = Arc::new(AtomicUsize::new(0));
    let _sub = session
        .subscribe(Box::new(ClosingObserver {
            session: session.clone(),
            count: count.clone(),
        }))
        .unwrap();

    assert!(session.is_closed());
    assert_eq!(count.load(Ordering::SeqCst), 1);

    session.set_offline(true);
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn recovery_batch_zero_count_stays_cleared_against_delayed_attempt_page() {
    let session = shadow_session(200);
    let controls = session.shadow_controls().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();

    rt.block_on(controls.inject(ScenarioInput::LinkDown {
        agent_ids: vec![AGENT_LOCATION_STREAM.to_owned(), AGENT_MAP_VIEW.to_owned()],
    }))
    .unwrap();
    rt.block_on(controls.inject(ScenarioInput::LinkUp {
        recovery_paused: vec![AGENT_LOCATION_STREAM.to_owned(), AGENT_MAP_VIEW.to_owned()],
    }))
    .unwrap();

    let with_banner = session
        .wait_until(
            |s| {
                s.recovery_banner
                    .as_ref()
                    .is_some_and(|b| b.unresolved_count == 2)
            },
            TIMEOUT,
        )
        .unwrap();
    let batch = with_banner.recovery_banner.clone().unwrap();

    // Confirmed zero-count batch arrives at a newer revision.
    session.apply_confirmed_recovery_batch(MobileRecoveryBatch {
        recovery_id: batch.recovery_id.clone(),
        revision: batch.revision + 1,
        created_at_ms: batch.created_at_ms,
        total_leads: batch.total_leads,
        unresolved_count: 0,
    });
    let cleared = session.snapshot();
    assert!(cleared.recovery_banner.is_none());

    // Delayed attempt page arrives with remaining_unresolved > 0; banner must remain cleared.
    session.apply_recovery_attempt_outcomes(MobileResumeAllResult {
        recovery_id: batch.recovery_id.clone(),
        outcomes: vec![MobileRecoveryLeadOutcome {
            lead_id: AGENT_MAP_VIEW.to_owned(),
            status: MobileRecoveryOutcomeStatus::FailedRetryable,
            error_class: Some("TransientNetwork".to_owned()),
            detail: "delayed page".to_owned(),
        }],
        next_page_token: String::new(),
        has_more: false,
        remaining_unresolved: 1,
    });

    // Stale lower-revision batch must also be ignored.
    session.apply_confirmed_recovery_batch(batch.clone());

    let after = session.snapshot();
    assert!(after.recovery_banner.is_none());
    assert!(
        after
            .recovery_outcomes
            .iter()
            .any(|o| o.lead_id == AGENT_MAP_VIEW
                && o.status == MobileRecoveryOutcomeStatus::FailedRetryable)
    );

    session.close();
}

#[test]
fn account_lifecycle_graceful_drain_vs_force_migrate_pins() {
    let session = shadow_session(200);
    let initial = session.snapshot();
    let north = initial
        .accounts
        .iter()
        .find(|a| a.id == ACCOUNT_NORTH)
        .expect("codex-north present in atlas fixture");
    assert_eq!(north.status, MobileAccountLifecycleStatus::Active);
    let pins_before = north.active_pins;
    assert!(pins_before > 0);

    let drain_receipt = session
        .set_account_status(
            HARNESS_CODEX.to_owned(),
            ACCOUNT_NORTH.to_owned(),
            MobileAccountLifecycleStatus::Draining,
            MobileAccountDrainPolicy::KeepPins,
        )
        .unwrap();
    assert_eq!(drain_receipt.phase, MobileReceiptPhase::Completed);

    let drained = session
        .wait_until(
            |s| {
                s.accounts.iter().any(|a| {
                    a.id == ACCOUNT_NORTH && a.status == MobileAccountLifecycleStatus::Draining
                })
            },
            TIMEOUT,
        )
        .unwrap();
    let north_draining = drained
        .accounts
        .iter()
        .find(|a| a.id == ACCOUNT_NORTH)
        .unwrap();
    assert_eq!(north_draining.active_pins, pins_before);

    let force_receipt = session
        .set_account_status(
            HARNESS_CODEX.to_owned(),
            ACCOUNT_NORTH.to_owned(),
            MobileAccountLifecycleStatus::Disconnected,
            MobileAccountDrainPolicy::ForceMigratePins,
        )
        .unwrap();
    assert_eq!(force_receipt.phase, MobileReceiptPhase::Completed);

    let disconnected = session
        .wait_until(
            |s| {
                s.accounts.iter().any(|a| {
                    a.id == ACCOUNT_NORTH
                        && a.status == MobileAccountLifecycleStatus::Disconnected
                        && a.active_pins == 0
                })
            },
            TIMEOUT,
        )
        .unwrap();
    let north_disconnected = disconnected
        .accounts
        .iter()
        .find(|a| a.id == ACCOUNT_NORTH)
        .unwrap();
    assert_eq!(north_disconnected.active_pins, 0);

    session.close();
}

#[test]
fn uniffi_connect_constructor_and_typed_actions() {
    let session = MobileSession::connect(
        MobileBackendMode::Shadow,
        ENV_LOCAL.to_owned(),
        "principal-mobile".to_owned(),
        "device-android-test".to_owned(),
        None,
    )
    .unwrap();
    let initial = session
        .wait_until(
            |s| s.connection == MobileConnectionState::Live && !s.missions.is_empty(),
            TIMEOUT,
        )
        .unwrap();
    let rev_initial = initial
        .missions
        .iter()
        .find(|m| m.id == MISSION_LIVE)
        .expect("live mission present")
        .revision;

    let search = session
        .search("courier".to_owned(), 20, String::new())
        .unwrap();
    assert!(!search.hits.is_empty());

    let answer = session
        .answer_request(
            REQUEST_REFRESH.to_owned(),
            MobileRequestAnswer::OptionKey {
                key: "every-5s".to_owned(),
            },
        )
        .unwrap();
    assert_eq!(answer.phase, MobileReceiptPhase::Completed);

    let after_answer = session
        .wait_until(
            move |s| {
                s.missions
                    .iter()
                    .any(|m| m.id == MISSION_LIVE && m.revision > rev_initial)
            },
            TIMEOUT,
        )
        .unwrap();
    let rev_after_answer = after_answer
        .missions
        .iter()
        .find(|m| m.id == MISSION_LIVE)
        .unwrap()
        .revision;

    let pause = session.pause_tree(MISSION_LIVE.to_owned()).unwrap();
    assert!(matches!(
        pause.phase,
        MobileReceiptPhase::Accepted | MobileReceiptPhase::Completed
    ));

    let after_pause = session
        .wait_until(
            move |s| {
                s.missions.iter().any(|m| {
                    m.id == MISSION_LIVE && m.revision > rev_after_answer && m.pause_phase != "Live"
                })
            },
            TIMEOUT,
        )
        .unwrap();
    let rev_after_pause = after_pause
        .missions
        .iter()
        .find(|m| m.id == MISSION_LIVE)
        .unwrap()
        .revision;

    let resume = session.resume_tree(MISSION_LIVE.to_owned()).unwrap();
    assert!(matches!(
        resume.phase,
        MobileReceiptPhase::Accepted | MobileReceiptPhase::Completed
    ));
    session
        .wait_until(
            move |s| {
                s.missions.iter().any(|m| {
                    m.id == MISSION_LIVE && m.revision > rev_after_pause && m.pause_phase == "Live"
                })
            },
            TIMEOUT,
        )
        .unwrap();

    session.close();
}
