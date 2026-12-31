//! Two daemons, A and B, with a state folder each and one install folder.

use std::thread::JoinHandle;

use super::serving::Serving;
use super::*;

/// B's update from A's install folder, with B's own state folder.
fn neighbour(fx: &Fixture) -> ActivationPlan {
    let state_dir = fx.root.0.join("state-b");
    akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
    ActivationPlan {
        update_id: "upd-b".into(),
        state_dir,
        ..fx.plan.clone()
    }
}

#[tokio::test]
async fn an_update_from_another_state_folder_is_refused_at_every_step_and_leaves_the_staged_files()
{
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("two-updates", "upd-a");
    seed_predecessor(&fx.db(), "upd-a");
    let plan = neighbour(&fx);
    let b = Arc::new(LiveHooks::new(&fx, None, Preflight::Pass));
    let refusals = Arc::new(Mutex::new(Vec::new()));
    let points = [
        ActivationFaultPoint::AfterFence,
        ActivationFaultPoint::AfterStage,
        ActivationFaultPoint::AfterJournal,
        ActivationFaultPoint::AfterMemberSwap(2),
    ];
    let mut a = LiveHooks::new(&fx, None, Preflight::Pass);
    for point in points {
        let (plan, b, refusals) = (plan.clone(), b.clone(), refusals.clone());
        let bin_dir = fx.bin_dir().to_path_buf();
        a = a.with_probe(point, move || {
            let files = contents(&bin_dir);
            let refused = run_apart(&plan, &b).expect_err("refused");
            assert_eq!(contents(&bin_dir), files, "{point:?}");
            refusals.lock().push(refused.to_string());
        });
    }

    run_activation(&fx.plan, &a).await.expect("A updates");
    let refusal = format!(
        "Another update of the Akort installation in {} is running.",
        fx.bin_dir().display()
    );
    assert_eq!(*refusals.lock(), vec![refusal; points.len()]);
    assert_eq!(b.calls(), Vec::<String>::new());
    assert_eq!(listing(&plan.state_dir), BTreeSet::new());
    fx.assert_all_new();
    fx.assert_swapping_with_old_saved();
}

type Start = JoinHandle<Result<Arc<InstallFence>, DaemonError>>;

#[tokio::test]
async fn a_start_during_another_daemons_swap_waits_and_then_settles_the_committed_binaries() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("start-waits", "upd-a");
    seed_predecessor(&fx.db(), "upd-a");
    let start: Arc<Mutex<Option<Start>>> = Arc::default();
    let is_waiting = |start: &Mutex<Option<Start>>| {
        start
            .lock()
            .as_ref()
            .is_some_and(|start| !start.is_finished())
    };
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_fence(InstallFence::enter(&fx.binary).expect("A runs"))
        .with_probe(ActivationFaultPoint::AfterMemberSwap(0), {
            let (start, binary) = (start.clone(), fx.binary.clone());
            move || {
                let (starting, started) = std::sync::mpsc::channel();
                let binary = binary.clone();
                *start.lock() = Some(std::thread::spawn(move || {
                    starting.send(()).expect("the update waits");
                    InstallFence::enter(&binary)
                }));
                started
                    .recv_timeout(Duration::from_secs(5))
                    .expect("B starts");
            }
        })
        .with_probe(ActivationFaultPoint::AfterMemberSwap(4), {
            let start = start.clone();
            move || {
                std::thread::sleep(Duration::from_millis(100));
                assert!(is_waiting(&start), "B waits for the swap");
            }
        });

    run_activation(&fx.plan, &hooks).await.expect("A updates");
    assert!(is_waiting(&start), "B waits until A's process is gone");
    fx.assert_swapping_with_old_saved();
    drop(hooks);

    let start = start.lock().take().expect("B");
    let b = start
        .join()
        .expect("join")
        .expect("B starts within its 30 s limit");
    assert!(b.holds_in_use() && !b.holds_exclusive());
    fx.assert_all_new();
    fx.assert_settled();
    let (_a, recovery) = boot(&fx, "2.0.0");
    assert!(
        matches!(recovery, BootRecovery::ForwardPending(_)),
        "{recovery:?}"
    );
}

#[tokio::test]
async fn a_start_settles_the_swap_another_daemon_crashed_in_and_leaves_its_database_to_it() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("start-settles", "upd-a");
    let before = seed_predecessor(&fx.db(), "upd-a");
    let hooks = LiveHooks::new(&fx, None, Preflight::PassLeavingWal)
        .with_fault(ActivationFaultPoint::AfterPreflight, FaultAction::Crash);
    run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    drop(hooks);
    fx.assert_all_new();

    let state_b = neighbour(&fx).state_dir;
    let b = InstallFence::enter(&fx.binary).expect("B settles A's binaries");
    assert_eq!(
        recover_interrupted_update_on_boot(&state_b, "1.0.0").expect("B's own state"),
        BootRecovery::NormalBoot
    );
    fx.assert_all_old();
    fx.assert_settled();
    let marker = read_update_lock_state(&fx.state_dir)
        .expect("read")
        .expect("A's marker stays for A");
    assert!(!marker.activation_committed && !marker.db_restored);
    assert!(fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    assert_eq!(
        schema_of(&fx.db()),
        LATER_SCHEMA_VERSION,
        "B did not touch A's database"
    );

    let (_a, recovery) = boot(&fx, "1.0.0");
    assert!(
        matches!(
            recovery,
            BootRecovery::RolledBack {
                relaunch_required: false,
                ..
            }
        ),
        "{recovery:?}"
    );
    assert_predecessor_restored(&fx, &before);
    assert!(!is_activation_locked(&fx.state_dir));
    assert!(b.holds_in_use(), "B runs all along");
}

#[tokio::test]
async fn a_daemon_whose_update_failed_before_its_drain_still_serves_and_blocks_a_neighbours_update()
{
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("failed-start", "upd-a");
    let serving = Serving::open(&fx);
    let fence = InstallFence::enter(&fx.binary).expect("A runs");
    let plan = neighbour(&fx);
    let refusal = format!(
        "Another Akort daemon is running from {}. Stop it, then update.",
        fx.bin_dir().display()
    );
    for (step, point) in [
        ActivationFaultPoint::AfterFence,
        ActivationFaultPoint::AfterStage,
        ActivationFaultPoint::AfterJournal,
        ActivationFaultPoint::FirstMarkerSync,
    ]
    .into_iter()
    .enumerate()
    {
        let a = LiveHooks::new(&fx, None, Preflight::Pass)
            .with_fence(fence.clone())
            .with_fault(point, FaultAction::Fail("early".into()));
        let error = run_activation(&fx.with_update(&format!("upd-a-{step}")), &a)
            .await
            .expect_err("A's update fails");
        assert!(error.to_string().contains("early"), "{point:?}: {error}");
        assert!(fence.holds_in_use() && !fence.holds_exclusive());

        let b = LiveHooks::new(&fx, None, Preflight::Pass);
        let refused = run_activation(&plan, &b).await.expect_err("B is refused");
        assert_eq!(refused.to_string(), refusal, "{point:?}");
        assert_eq!(b.calls(), Vec::<String>::new());
        assert_eq!(listing(&plan.state_dir), BTreeSet::new());

        serving.assert_undisturbed(&a).await;
        fx.assert_all_old();
        fx.assert_settled();
    }
    shutdown(serving.daemon);
}
