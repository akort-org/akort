//! `commit_decision`, a commit marker whose write half-failed, and the void first marker.

use super::super::lock::acquire_update_lock_probed;
use super::*;

fn fail(why: &str) -> FaultAction {
    FaultAction::Fail(why.into())
}

fn marker(fx: &Fixture, committed: bool) -> UpdateLockState {
    let mut state = UpdateLockState::draining(&fx.plan, fx.binary.clone(), 1).expect("state");
    state.activation_committed = committed;
    state
}

#[test]
fn the_decision_follows_the_marker_and_leaves_it_unchanged() {
    let fx = fixture("decide");
    let decide = |id: &str| commit_decision(&fx.state_dir, id);
    assert_eq!(decide("upd-1").expect("none"), CommitDecision::NotCommitted);
    for (committed, expected) in [
        (false, CommitDecision::NotCommitted),
        (true, CommitDecision::Committed),
    ] {
        write_update_lock_state(&fx.state_dir, &marker(&fx, committed)).expect("write");
        assert_eq!(decide("upd-1").expect("decided"), expected);
        assert_eq!(
            read_update_lock_state(&fx.state_dir).expect("read"),
            Some(marker(&fx, committed))
        );
    }
    assert_eq!(
        decide("upd-other").expect("another update"),
        CommitDecision::NotCommitted
    );
    std::fs::write(fx.state_dir.join(UPDATE_LOCK_FILE), b"{").expect("corrupt");
    let error = decide("upd-1").expect_err("undecided");
    assert!(error.to_string().contains(UPDATE_LOCK_FILE), "{error}");
}

#[test]
fn a_marker_of_schema_1_is_refused() {
    let fx = fixture("schema-1");
    let mut old = serde_json::to_value(marker(&fx, false)).expect("json");
    old["schema_version"] = 1.into();
    std::fs::write(fx.state_dir.join(UPDATE_LOCK_FILE), old.to_string()).expect("write");
    assert!(matches!(
        read_update_lock_state(&fx.state_dir),
        Err(DaemonError::QuarantineRejected(_))
    ));
    recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect_err("the start stops");
}

#[tokio::test]
async fn a_commit_whose_sync_failed_goes_forward_once_the_marker_is_written_again() {
    let fx = fixture("commit-forward");
    let runtime = FakeRuntime::new(&fx.binary)
        .with_fault(ActivationFaultPoint::CommitMarkerSync, fail("folder sync"));
    run_activation(&fx.plan, &runtime)
        .await
        .expect("the update is committed");
    assert_eq!(
        runtime.calls.lock().last().map(String::as_str),
        Some("launch")
    );
    let state = read_update_lock_state(&fx.state_dir)
        .expect("read")
        .expect("marker");
    assert!(
        state.activation_committed,
        "noting the error kept the commit"
    );
    assert!(
        state
            .last_error
            .is_some_and(|error| error.contains("folder sync"))
    );
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::ForwardPending(_)
    ));
    fx.assert_all_new();
    assert!(candidate_ran(&fx.state_dir), "the new database is kept");
    assert_eq!(fx.extra_files(), Vec::<String>::new());
}

async fn undecided(fx: &Fixture) {
    let runtime = FakeRuntime::new(&fx.binary)
        .with_fault(ActivationFaultPoint::CommitMarkerSync, fail("folder sync"))
        .with_fault(ActivationFaultPoint::CommitDecisionWrite, fail("still"));
    run_activation(&fx.plan, &runtime)
        .await
        .expect_err("undecided");
    assert_eq!(
        runtime.calls.lock().last().map(String::as_str),
        Some("resume_after_rollback:true")
    );
    fx.assert_all_new();
    assert_eq!(fx.journal().phase, BundlePhase::Swapping);
    assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    assert!(fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
}

#[tokio::test]
async fn an_undecided_commit_touches_nothing_and_the_next_boot_goes_forward() {
    let fx = fixture("undecided-forward");
    undecided(&fx).await;
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::ForwardPending(_)
    ));
    fx.assert_all_new();
    assert!(candidate_ran(&fx.state_dir));
}

#[tokio::test]
async fn an_undecided_commit_whose_rename_a_machine_crash_lost_rolls_back_both_sides() {
    let fx = fixture("undecided-lost");
    undecided(&fx).await;
    let mut before = read_update_lock_state(&fx.state_dir)
        .expect("read")
        .expect("marker");
    before.activation_committed = false;
    before.phase = UpdateLockPhase::Draining;
    write_update_lock_state(&fx.state_dir, &before).expect("the rename is lost");
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::RolledBack { .. }
    ));
    assert_rolled_back(&fx);
}

fn acquire_with(
    fx: &Fixture,
    update_id: &str,
    failing: &'static [ActivationFaultPoint],
) -> Result<UpdateLockGuard, DaemonError> {
    let initial = UpdateLockState {
        update_id: update_id.into(),
        ..marker(fx, false)
    };
    let faults = |point| match failing.contains(&point) {
        true => fail("injected"),
        false => FaultAction::Continue,
    };
    acquire_update_lock_probed(&fx.state_dir, initial, &faults).map_err(DaemonError::from)
}

#[test]
fn a_failed_first_marker_is_deleted() {
    for failing in [
        &[ActivationFaultPoint::FirstMarkerSync][..],
        &[
            ActivationFaultPoint::FirstMarkerSync,
            ActivationFaultPoint::MarkerDeleteSync,
        ],
    ] {
        let fx = fixture("marker-deleted");
        assert!(acquire_with(&fx, "upd-a", failing).is_err());
        assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
        assert!(!is_activation_locked(&fx.state_dir));
        acquire_with(&fx, "upd-b", &[]).expect("the next update runs");
    }
}

#[test]
fn a_first_marker_that_cannot_be_deleted_is_void_until_the_next_update_replaces_it() {
    const STUCK: &[ActivationFaultPoint] = &[
        ActivationFaultPoint::FirstMarkerSync,
        ActivationFaultPoint::MarkerDelete,
    ];
    let fx = fixture("marker-void");
    let path = fx.state_dir.join(UPDATE_LOCK_FILE);
    assert!(acquire_with(&fx, "upd-a", STUCK).is_err());
    let left = std::fs::read(&path).expect("the marker is still there");
    assert_eq!(read_update_lock_state(&fx.state_dir).expect("read"), None);
    assert!(!is_activation_locked(&fx.state_dir));
    assert_eq!(std::fs::read(&path).expect("readers never delete it"), left);

    assert!(acquire_with(&fx, "upd-b", STUCK).is_err());
    assert_eq!(read_update_lock_state(&fx.state_dir).expect("read"), None);
    assert!(!is_activation_locked(&fx.state_dir));

    let guard = acquire_with(&fx, "upd-c", &[ActivationFaultPoint::MarkerDelete])
        .expect("its own marker replaces the void one");
    let current = read_update_lock_state(&fx.state_dir)
        .expect("read")
        .expect("marker");
    assert_eq!(current.update_id, "upd-c");
    assert!(is_activation_locked(&fx.state_dir));
    guard.clear().expect("clear");
    assert!(!is_activation_locked(&fx.state_dir));
}

#[test]
fn a_void_id_never_hides_the_marker_of_a_later_update() {
    let fx = fixture("marker-reused");
    let stuck = acquire_with(
        &fx,
        "upd-a",
        &[
            ActivationFaultPoint::FirstMarkerSync,
            ActivationFaultPoint::MarkerDelete,
        ],
    );
    assert!(stuck.is_err());
    let _guard = acquire_with(&fx, "upd-a", &[]).expect("the same update again");
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("read")
            .is_some()
    );
}

#[tokio::test]
async fn a_marker_that_returns_after_a_machine_crash_changes_nothing_at_boot() {
    let fx = fixture("marker-returns");
    write_update_lock_state(&fx.state_dir, &marker(&fx, false)).expect("it came back");
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::RolledBack {
            relaunch_required: false,
            ..
        }
    ));
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    fx.assert_all_old();
}
