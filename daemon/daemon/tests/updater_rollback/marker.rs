//! A first update marker whose write half-failed, seen by the running daemon, its requests and the next update.

use std::sync::atomic::AtomicBool;

use super::serving::Serving;
use super::*;

fn fail() -> FaultAction {
    FaultAction::Fail("injected".into())
}

/// Fails the first marker's folder sync, and `cleanup` while the marker is removed again.
fn failing_start(fx: &Fixture, cleanup: Option<ActivationFaultPoint>) -> LiveHooks {
    let hooks = LiveHooks::new(fx, None, Preflight::Pass)
        .with_fault(ActivationFaultPoint::FirstMarkerSync, fail());
    match cleanup {
        Some(point) => hooks.with_fault(point, fail()),
        None => hooks,
    }
}

#[tokio::test]
async fn a_failed_first_marker_fails_the_update_stops_no_agent_and_lets_the_next_update_run() {
    let _serial = SERIAL.lock().await;
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    for (cleanup, left_behind) in [
        (None, false),
        (Some(ActivationFaultPoint::MarkerDeleteSync), false),
        (Some(ActivationFaultPoint::MarkerDelete), true),
    ] {
        let fx = Fixture::new("first-marker", "unused");
        let serving = Serving::open(&fx);
        let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
        let update_id = serving.apply(&server).await;
        let hooks = Arc::new(failing_start(&fx, cleanup));
        let runtime = install_activation_runtime(&fx.state_dir, hooks.clone());

        dispatch_pending_activation(&serving.daemon)
            .await
            .expect_err("the update does not start");
        let marker = std::fs::read_to_string(fx.state_dir.join(UPDATE_LOCK_FILE)).ok();
        assert_eq!(marker.is_some(), left_behind, "{cleanup:?}");
        assert!(marker.is_none_or(|marker| marker.contains(&update_id)));
        serving.assert_failed("FirstMarkerSync").await;
        serving.assert_undisturbed(&hooks).await;
        serving
            .create_pairing_offer()
            .await
            .expect("a guarded request works");
        fx.assert_all_old();
        fx.assert_settled();
        drop(runtime);

        let next = LiveHooks::new(&fx, Some(serving.daemon), Preflight::Pass);
        run_activation(&fx.with_update("upd-next"), &next)
            .await
            .expect("the next update runs");
        assert_eq!(next.calls().last().map(String::as_str), Some("launch"));
        let marker = read_update_lock_state(&fx.state_dir)
            .expect("read")
            .expect("marker");
        assert!(marker.activation_committed && marker.update_id == "upd-next");
        fx.assert_all_new();
    }
}

#[tokio::test]
async fn a_first_marker_that_a_machine_crash_brings_back_is_deleted_at_boot_and_changes_nothing() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("marker-back", "upd-back");
    let before = seed_predecessor(&fx.db(), "upd-back");
    let marker = fx.state_dir.join(UPDATE_LOCK_FILE);
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let hooks = failing_start(&fx, Some(ActivationFaultPoint::MarkerDeleteSync)).with_probe(
        ActivationFaultPoint::MarkerDelete,
        {
            let (marker, deleted) = (marker.clone(), deleted.clone());
            move || *deleted.lock() = std::fs::read(&marker).expect("the renamed marker")
        },
    );
    run_activation(&fx.plan, &hooks)
        .await
        .expect_err("the update does not start");
    drop(hooks);
    assert!(!marker.exists());

    std::fs::write(&marker, &*deleted.lock()).expect("the deletion is lost");
    assert!(is_activation_locked(&fx.state_dir));
    let (_fence, recovery) = boot(&fx, "1.0.0");
    assert!(
        matches!(&recovery, BootRecovery::RolledBack { relaunch_required: false, state } if state.update_id == "upd-back"),
        "{recovery:?}"
    );
    assert!(!marker.exists());
    assert!(!is_activation_locked(&fx.state_dir));
    fx.assert_all_old();
    fx.assert_settled();
    assert_predecessor_restored(&fx, &before);
}

/// Stops the request thread even when the test fails before it does so itself.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn guarded_requests_across_a_void_marker_never_touch_the_marker_of_the_next_update() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("marker-void", "upd-void");
    seed_predecessor(&fx.db(), "upd-void");
    let stuck = failing_start(&fx, Some(ActivationFaultPoint::MarkerDelete));
    run_activation(&fx.plan, &stuck)
        .await
        .expect_err("the update does not start");
    drop(stuck);
    assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    assert!(!is_activation_locked(&fx.state_dir), "the marker is void");

    let stop = Arc::new(AtomicBool::new(false));
    let (saw_void, first_request) = std::sync::mpsc::channel();
    let requests = std::thread::spawn({
        let (stop, state_dir) = (stop.clone(), fx.state_dir.clone());
        move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let mut locked = is_activation_locked(&state_dir);
            saw_void.send(!locked).expect("the test waits");
            while !stop.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
                locked = is_activation_locked(&state_dir);
            }
            locked
        }
    });
    let stopping = StopOnDrop(stop);
    assert!(
        first_request
            .recv_timeout(Duration::from_secs(5))
            .expect("a first request"),
        "requests start while the marker is void"
    );

    let mut next = LiveHooks::new(&fx, None, Preflight::Pass);
    let checked = Arc::new(AtomicUsize::new(0));
    let points = [
        ActivationFaultPoint::FirstMarkerSync,
        ActivationFaultPoint::BeforeDrain,
        ActivationFaultPoint::AfterSnapshot,
        ActivationFaultPoint::AfterSwap,
        ActivationFaultPoint::AfterCommit,
    ];
    for point in points {
        let (state_dir, checked) = (fx.state_dir.clone(), checked.clone());
        next = next.with_probe(point, move || {
            let marker = || std::fs::read(state_dir.join(UPDATE_LOCK_FILE)).expect("marker");
            let written = marker();
            assert!(String::from_utf8_lossy(&written).contains("upd-next"));
            assert!(is_activation_locked(&state_dir), "{point:?}");
            assert_eq!(marker(), written, "{point:?}");
            checked.fetch_add(1, Ordering::SeqCst);
        });
    }
    run_activation(&fx.with_update("upd-next"), &next)
        .await
        .expect("the next update completes");
    drop(stopping);
    assert!(
        requests.join().expect("requests"),
        "the last request saw the marker of the next update"
    );
    assert_eq!(checked.load(Ordering::SeqCst), points.len());
    let (_fence, recovery) = boot(&fx, "2.0.0");
    assert!(
        matches!(&recovery, BootRecovery::ForwardPending(state) if state.update_id == "upd-next"),
        "{recovery:?}"
    );
    fx.assert_all_new();
    fx.assert_settled();
}
