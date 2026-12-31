//! Steps 1 to 4 of an update, the install folder's locks, failed rollbacks, and boots into a folder with a journal.

use super::*;

const NO_WAIT: Duration = Duration::ZERO;

fn enter(fx: &Fixture) -> Result<Arc<InstallFence>, DaemonError> {
    InstallFence::enter_within(&fx.binary, NO_WAIT)
}

/// Runs an update of a daemon that entered the folder at boot, and asserts it was refused without any effect.
async fn refused(fx: &Fixture, runtime: FakeRuntime) -> String {
    let error = run_activation(&fx.plan, &runtime)
        .await
        .expect_err("refused");
    assert!(
        runtime.calls.lock().is_empty(),
        "nothing drained or restarted: {:?}",
        runtime.calls.lock()
    );
    assert!(!is_activation_locked(&fx.state_dir));
    assert_eq!(fx.extra_files(), Vec::<String>::new());
    if let Some(fence) = &runtime.fence {
        assert!(fence.holds_in_use() && !fence.holds_exclusive());
    }
    error.to_string()
}

fn serving(fx: &Fixture) -> FakeRuntime {
    FakeRuntime {
        fence: Some(enter(fx).expect("boot")),
        ..FakeRuntime::new(&fx.binary)
    }
}

#[tokio::test]
async fn a_failure_in_steps_1_to_4_leaves_the_daemon_serving_and_holding_its_shared_lock() {
    for point in [
        ActivationFaultPoint::AfterFence,
        ActivationFaultPoint::AfterStage,
        ActivationFaultPoint::AfterJournal,
        ActivationFaultPoint::FirstMarkerSync,
    ] {
        let fx = fixture("early-failure");
        let runtime = serving(&fx).with_fault(point, FaultAction::Fail("early".into()));
        let fence = runtime.fence.clone().expect("fence");
        let error = refused(&fx, runtime).await;
        assert!(error.contains("early"), "{point:?}: {error}");
        fx.assert_all_old();

        let other = InstallFence::for_binary(&fx.binary).expect("fence");
        let error = other
            .begin_update()
            .expect_err("the first daemon still runs");
        assert!(
            error.to_string().contains("Another Akort daemon"),
            "{error}"
        );
        drop(fence);
        other.begin_update().expect("the folder is free");
    }
}

#[tokio::test]
async fn another_running_daemon_refuses_an_update() {
    let fx = fixture("two-daemons");
    let runtime = serving(&fx);
    let other = enter(&fx).expect("a second daemon runs from the folder");
    let error = refused(&fx, runtime).await;
    let dir = fx.bin_dir().display();
    assert_eq!(
        error,
        format!("Another Akort daemon is running from {dir}. Stop it, then update.")
    );
    drop(other);
    let runtime = serving(&fx);
    run_activation(&fx.plan, &runtime)
        .await
        .expect("alone, it updates");
    fx.assert_all_new();
}

#[test]
fn a_running_update_refuses_a_second_one_and_holds_back_boots() {
    let fx = fixture("update-running");
    let updating = enter(&fx).expect("boot");
    updating.begin_update().expect("step 1");
    assert!(updating.holds_exclusive());
    let second = InstallFence::for_binary(&fx.binary).expect("fence");
    let error = second.begin_update().expect_err("refused");
    assert!(error.to_string().contains("Another update"), "{error}");
    let error = enter(&fx).err().expect("a boot waits, then fails");
    let dir = fx.bin_dir().display();
    assert_eq!(
        error.to_string(),
        format!("The Akort installation in {dir} is being updated.")
    );
    updating.hand_back();
    enter(&fx).expect("boots again");
}

#[tokio::test]
async fn staging_refuses_a_tampered_artifact_and_a_folder_it_cannot_trust() {
    let mut fx = fixture("tampered");
    fx.plan.staged_sha256 = "0".repeat(64);
    let error = refused(&fx, serving(&fx)).await;
    assert!(error.contains("signed digest"), "{error}");

    let fx = fixture_with_artifact("bare-binary", NEW_BINARY);
    let error = refused(&fx, serving(&fx)).await;
    assert!(error.contains("not a release archive"), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn staging_refuses_an_installed_symlink() {
    let fx = fixture("symlinked");
    let desktop = fx.bin_dir().join("akort-desktop");
    let elsewhere = fx._root.0.join("elsewhere");
    std::fs::rename(&desktop, &elsewhere).expect("move");
    std::os::unix::fs::symlink(&elsewhere, &desktop).expect("symlink");
    let error = refused(&fx, serving(&fx)).await;
    assert!(
        error.contains("akort-desktop is not a regular file"),
        "{error}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_without_write_access_serves_but_does_not_update() {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture("read-only");
    let chmod = |mode| {
        std::fs::set_permissions(fx.bin_dir(), std::fs::Permissions::from_mode(mode))
            .expect("chmod")
    };
    chmod(0o555);
    if std::fs::write(fx.bin_dir().join("probe"), b"").is_ok() {
        let _ = std::fs::remove_file(fx.bin_dir().join("probe"));
        chmod(0o755);
        eprintln!("running as root, which no folder refuses");
        return;
    }
    let fence = enter(&fx).expect("a package manager's folder needs no lock");
    assert!(!fence.holds_in_use());
    let runtime = FakeRuntime {
        fence: Some(fence),
        ..FakeRuntime::new(&fx.binary)
    };
    let error = run_activation(&fx.plan, &runtime)
        .await
        .expect_err("refused");
    chmod(0o755);
    assert!(error.to_string().contains("is not writable"), "{error}");
    assert!(runtime.calls.lock().is_empty());
    assert!(!is_activation_locked(&fx.state_dir));
    assert_eq!(fx.extra_files(), Vec::<String>::new());
}

#[test]
fn a_full_disk_names_the_folder() {
    let full = || DaemonError::Io(std::io::ErrorKind::StorageFull.into());
    let error = name_full_disk(Path::new("/opt/akort"), full()).to_string();
    assert!(error.contains("disk of /opt/akort is full"), "{error}");
    let other = name_full_disk(Path::new("/opt/akort"), DaemonError::WriterStopped);
    assert!(matches!(other, DaemonError::WriterStopped));
}

#[tokio::test]
async fn a_boot_settles_the_bundle_and_the_database_follows_the_same_decision() {
    for (point, committed) in [
        (ActivationFaultPoint::AfterJournal, false),
        (ActivationFaultPoint::AfterSwapping, false),
        (ActivationFaultPoint::AfterMemberSwap(2), false),
        (ActivationFaultPoint::AfterPreflight, false),
        (ActivationFaultPoint::AfterCommit, true),
    ] {
        let fx = fixture("boot-settles");
        crash_at(&fx, point).await;
        let fence = enter(&fx).expect("boot");
        assert!(fence.holds_in_use() && !fence.holds_exclusive());
        assert_eq!(fx.extra_files(), Vec::<String>::new(), "{point:?}");
        let recovery =
            recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("database");
        if committed {
            fx.assert_all_new();
            assert!(matches!(recovery, BootRecovery::ForwardPending(_)));
        } else {
            fx.assert_all_old();
            assert!(!matches!(recovery, BootRecovery::ForwardPending(_)));
            assert!(!candidate_ran(&fx.state_dir));
            assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
        }
    }
}

#[tokio::test]
async fn an_update_whose_state_folder_is_gone_is_rolled_back() {
    let fx = fixture("owner-gone");
    crash_at(&fx, ActivationFaultPoint::AfterCommit).await;
    std::fs::remove_dir_all(&fx.state_dir).expect("remove the owner");
    enter(&fx).expect("another daemon boots");
    fx.assert_all_old();
    assert_eq!(fx.extra_files(), Vec::<String>::new());
}

#[tokio::test]
async fn an_in_process_rollback_that_crashes_is_finished_by_the_next_boot() {
    for restored in 0..BUNDLE_BINARIES.len() {
        let fx = fixture("rollback-crash");
        let mut runtime = serving(&fx).with_fault(
            ActivationFaultPoint::AfterMemberRestore(restored),
            FaultAction::Crash,
        );
        runtime.preflight_fails = true;
        run_activation(&fx.plan, &runtime)
            .await
            .expect_err("crashed");
        assert_eq!(fx.journal().phase, BundlePhase::Restoring);
        assert_eq!(
            runtime.calls.lock().last().map(String::as_str),
            Some("release"),
            "a dead process restarts nothing"
        );
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot");
        assert_rolled_back(&fx);
    }
}

#[tokio::test]
async fn an_in_process_rollback_that_fails_restarts_and_the_next_boot_finishes_it() {
    for (failing, rollback_failing, released) in [
        (
            ActivationFaultPoint::AfterDrain,
            ActivationFaultPoint::BeforeJournalDelete,
            false,
        ),
        (
            ActivationFaultPoint::AfterPreflight,
            ActivationFaultPoint::BeforeDone,
            true,
        ),
    ] {
        let fx = fixture("rollback-fails");
        let runtime = serving(&fx)
            .with_fault(failing, FaultAction::Fail("the update".into()))
            .with_fault(rollback_failing, FaultAction::Fail("the rollback".into()));
        let error = run_activation(&fx.plan, &runtime)
            .await
            .expect_err("both failed")
            .to_string();
        assert!(
            error.contains("the update") && error.contains("the rollback"),
            "{error}"
        );
        let restarts: Vec<String> = runtime
            .calls
            .lock()
            .iter()
            .filter(|call| call.starts_with("resume_after_rollback"))
            .cloned()
            .collect();
        assert_eq!(restarts, [format!("resume_after_rollback:{released}")]);
        let fence = runtime.fence.as_ref().expect("fence");
        assert!(fence.holds_exclusive(), "kept until the process is gone");
        assert_eq!(fx.journal().update_id, "upd-1");
        assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());

        drop(runtime);
        enter(&fx).expect("the restarted daemon");
        let recovery = recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("recover");
        assert!(matches!(recovery, BootRecovery::RolledBack { .. }));
        fx.assert_all_old();
        assert_eq!(fx.extra_files(), Vec::<String>::new());
        assert!(!candidate_ran(&fx.state_dir));
        assert!(!is_activation_locked(&fx.state_dir));
    }
}
