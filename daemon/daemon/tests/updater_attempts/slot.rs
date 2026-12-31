//! The slot between the saved end of one attempt and the start of the next, and ends that come late.

use std::sync::Arc;

use akort_daemon_runtime::internal;
use akort_daemon_updater::updater::control::{
    StageAttempt, StageEnd, UpdaterGate, UpdaterRuntimeOverrides, end_stage_attempt,
};
use akort_proto::v1::UpdatePhase;
use tokio::sync::watch;

use super::updater_host::*;

const VERSION: &str = "2.0.0";

#[tokio::test]
async fn two_failures_of_one_candidate_are_two_attempts_and_two_rows() {
    let host = Host::open("two-failures").await;
    host.server
        .publish(&Release::new("a", VERSION), Serve::Refuse);
    let mut commits = internal::commits(&host.daemon);
    for round in 1..=2 {
        host.check("a").await;
        host.settled().await;
        assert_eq!(host.phase().await, UpdatePhase::Failed);
        assert_eq!(host.attempt().await, None);
        assert_eq!(host.server.downloads("a"), round);
        assert_eq!(host.rows(), vec![failed(VERSION); round]);
        assert!(host.status().await.last_error.is_some());
        assert_eq!(signals(&mut commits).len(), 2, "its start and its end");
    }
    let keys = host.daemon.read(|state| {
        let rows = state.tables.activity.values();
        rows.map(|row| row.subject.clone().expect("subject").id)
            .collect::<Vec<_>>()
    });
    assert!(keys.iter().all(|key| key.starts_with("stage:")), "{keys:?}");
    assert_ne!(keys[0], keys[1]);
}

/// A host whose first download of release `a` has saved its end, but still has the slot.
pub async fn ended_in_slot(
    label: &str,
    serve: Serve,
    phase: UpdatePhase,
) -> (Host, Arc<UpdaterGate>) {
    let gate = UpdaterGate::closed();
    let overrides = UpdaterRuntimeOverrides {
        stage_ended_gate: Some(Arc::clone(&gate)),
        ..Default::default()
    };
    let host = Host::open_with(label, overrides).await;
    host.server.publish(&Release::new("a", VERSION), serve);
    host.check("a").await;
    within("the end of the download", gate.arrived(1)).await;
    assert_eq!(host.phase().await, phase);
    assert_eq!(host.server.downloads("a"), 1);
    (host, gate)
}

#[tokio::test]
async fn a_new_attempt_waits_for_the_slot_of_a_failed_one_and_holds_up_nobody() {
    let (host, gate) = ended_in_slot("slot-retry", Serve::Refuse, UpdatePhase::Failed).await;
    let status = host.status().await;
    assert_eq!(status.phase, Some(UpdatePhase::Failed as i32));
    assert_eq!(host.rows(), [failed(VERSION)]);

    host.server
        .publish(&Release::new("a", VERSION), Serve::Full);
    host.check("a").await;
    let second = host.attempt().await.expect("a second attempt");
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    let status = host.status().await;
    assert_eq!(status.phase, Some(UpdatePhase::Staging as i32));
    host.set_auto_stage(true).await;
    host.check("a").await;
    assert_eq!(host.attempt().await, Some(second), "a live attempt is kept");
    assert_eq!(host.server.downloads("a"), 1, "nothing was requested yet");

    gate.open();
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.server.downloads("a"), 2);
    assert_eq!(host.rows(), [failed(VERSION)]);
}

#[tokio::test]
async fn a_waiting_attempt_that_was_cancelled_never_starts() {
    let (host, gate) = ended_in_slot("slot-cancel", Serve::Refuse, UpdatePhase::Failed).await;
    host.check("a").await;
    assert!(host.attempt().await.is_some());
    host.cancel(None).await;
    assert_eq!(host.attempt().await, None);
    gate.open();
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Idle);
    assert_eq!(host.server.downloads("a"), 1);
    assert_eq!(host.rows(), [failed(VERSION)]);
}

#[tokio::test]
async fn a_waiting_attempt_for_another_candidate_starts_once_the_slot_is_free() {
    let (host, gate) = ended_in_slot("slot-other", Serve::Refuse, UpdatePhase::Failed).await;
    host.server
        .publish(&Release::new("b", "2.1.0"), Serve::Full);
    host.check("b").await;
    assert_eq!(host.server.downloads("b"), 0);
    gate.open();
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.state().await.staged.expect("staged").version, "2.1.0");
    assert_eq!(host.server.downloads("a"), 1);
    assert_eq!(host.server.downloads("b"), 1);
}

#[tokio::test]
async fn a_check_after_a_successful_end_keeps_staged_and_starts_nothing() {
    let (host, gate) = ended_in_slot("slot-staged", Serve::Full, UpdatePhase::Staged).await;
    host.check("a").await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.attempt().await, None);
    gate.open();
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.server.downloads("a"), 1);
    assert_eq!(host.rows(), []);
}

/// Tries to end `attempt` and tells whether that was accepted.
async fn end(host: &Host, attempt: &StageAttempt, end: StageEnd) -> bool {
    let (state_dir, attempt) = (host.dir.0.clone(), attempt.clone());
    let ended = host
        .daemon
        .host(move |tx| end_stage_attempt(tx, &state_dir, &attempt, end));
    within("an end", ended).await.expect("host").expect("saved")
}

#[tokio::test]
async fn only_the_saved_attempt_ends_and_only_once() {
    let host = Host::open("late-ends").await;
    let (open, held) = watch::channel(false);
    let (fail, failing) = watch::channel(false);
    let a = Release::new("a", VERSION);
    host.server.publish(&a, Serve::HalfThenHangUp(failing));
    host.check("a").await;
    host.server.downloads_reach("a", 1).await;
    let first = host.attempt().await.expect("a first attempt");
    fail.send_replace(true);
    host.settled().await;
    assert_eq!(host.rows(), [failed(VERSION)]);
    let error = || StageEnd::Failed("late".into());
    assert!(!end(&host, &first, error()).await, "it has ended");
    assert_eq!(host.phase().await, UpdatePhase::Failed);

    host.server.publish(&a, Serve::HalfUntil(held));
    host.check("a").await;
    host.server.downloads_reach("a", 2).await;
    let second = host.attempt().await.expect("a second attempt");
    let only_the_id_differs = StageAttempt {
        attempt_id: second.attempt_id.clone(),
        ..first.clone()
    };
    assert_ne!(first, second);
    assert_eq!(only_the_id_differs, second);
    let before = host.state().await.revision;
    assert!(!end(&host, &first, error()).await, "the first attempt");
    assert!(!end(&host, &first, StageEnd::Staged).await);
    let mut other = serde_json::to_value(&second).expect("json");
    other["candidate"]["sha256"] = "0".repeat(64).into();
    let other: StageAttempt = serde_json::from_value(other).expect("attempt");
    assert!(!end(&host, &other, error()).await, "another candidate");
    let state = host.state().await;
    assert_eq!(
        (phase_of(&state), state.revision),
        (UpdatePhase::Staging, before)
    );
    assert_eq!(host.attempt().await, Some(second.clone()));
    assert_eq!(host.rows(), [failed(VERSION)]);

    open.send_replace(true);
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert!(!end(&host, &second, error()).await, "a second time");
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.rows(), [failed(VERSION)]);

    let (_open, held) = watch::channel(false);
    let b = Release::new("b", "2.1.0");
    host.server.publish(&b, Serve::HalfUntil(held));
    host.check("b").await;
    host.server.downloads_reach("b", 1).await;
    let third = host.attempt().await.expect("a third attempt");
    host.cancel(None).await;
    assert!(!end(&host, &third, error()).await, "after a cancel");
    assert_eq!(host.phase().await, UpdatePhase::Idle);
    assert_eq!(host.rows(), [failed(VERSION)]);
}
