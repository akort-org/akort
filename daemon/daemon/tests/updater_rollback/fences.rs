use super::*;

#[tokio::test]
async fn a_crash_after_rollback_wrote_rolled_back_but_before_the_lock_cleared_finishes_on_boot() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f772", "upd-f772");
    let before = seed_predecessor(&fx.db(), "upd-f772");
    let hooks = LiveHooks::new(&fx, None, Preflight::PassLeavingWal)
        .with_fault(ActivationFaultPoint::AfterPreflight, FaultAction::Crash);
    run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("left behind");
    let snapshot = lock.pre_update_db_sha256.clone().expect("snapshot");

    std::fs::copy(fx.state_dir.join(PRE_UPDATE_DB_FILE), fx.db()).expect("restore db");
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(fx.sidecar(suffix));
    }
    std::fs::remove_file(fx.state_dir.join(PRE_UPDATE_DB_FILE)).expect("drop snapshot");
    std::fs::copy(fx.prev(), &fx.binary).expect("restore binary");
    std::fs::remove_file(fx.prev()).expect("drop prev");
    let mut state = updater_state(&fx.db());
    state["phase"] = (v1::UpdatePhase::RolledBack as i32).into();
    state["active_update_id"] = serde_json::Value::Null;
    state["pending_target"] = serde_json::Value::Null;
    state["last_error"] = "candidate health check failed".into();
    put_meta(&fx.db(), UPDATER_STATE_KEY, &state.to_string());
    rewrite_lock(&fx.state_dir, |state| {
        state.db_restored = true;
        state.binary_restored = true;
    });
    let restored_sha = sha256_file_hex(&fx.db()).expect("db sha");
    assert_ne!(
        restored_sha, snapshot,
        "the durable RolledBack write changed the restored database"
    );

    match recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot finishes") {
        BootRecovery::RolledBack {
            relaunch_required,
            state,
        } => {
            assert!(!relaunch_required);
            assert_eq!(state.update_id, "upd-f772");
        }
        other => panic!("expected the rollback to finish, got {other:?}"),
    }
    assert!(
        !fx.state_dir.join(UPDATE_LOCK_FILE).exists(),
        "lock removed"
    );
    assert_eq!(
        sha256_file_hex(&fx.db()).expect("db sha"),
        restored_sha,
        "the restored database is not touched again"
    );
    assert_predecessor_restored(&fx, &before);
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

/// A restored `VACUUM INTO` snapshot uses a rollback journal; the predecessor's next open puts it back in WAL.
fn reopen_journal_as_predecessor(db: &Path) {
    raw(db)
        .pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
}

#[tokio::test]
async fn a_stale_akortd_prev_is_never_restored_unless_it_is_the_recorded_predecessor() {
    let _serial = SERIAL.lock().await;
    const STALE: &[u8] = b"#!/bin/sh\n# akortd 0.9.0 stale leftover\nexit 0\n";
    let fx = Fixture::new("f773", "upd-f773-a");
    let before = seed_predecessor(&fx.db(), "upd-f773-a");
    std::fs::write(fx.prev(), STALE).expect("stale prev");

    let crashed = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterSnapshot, FaultAction::Crash);
    run_activation(&fx.plan, &crashed)
        .await
        .expect_err("crashed");
    assert!(
        !read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .expect("left")
            .binary_swapped
    );
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::RolledBack { .. }
    ));
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY,
        "an unswapped boot recovery never copies akortd.prev"
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), STALE);

    reopen_journal_as_predecessor(&fx.db());
    let failed = LiveHooks::new(&fx, None, Preflight::Pass).with_fault(
        ActivationFaultPoint::AfterSnapshot,
        FaultAction::Fail("before swap".into()),
    );
    run_activation(&fx.with_update("upd-f773-b"), &failed)
        .await
        .expect_err("failed");
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY,
        "an unswapped in-process rollback never copies akortd.prev"
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), STALE);
    assert_predecessor_restored(&fx, &before);

    std::fs::remove_file(fx.prev()).expect("clear stale");
    reopen_journal_as_predecessor(&fx.db());
    let swapped = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterSwap, FaultAction::Crash);
    let crash = run_activation(&fx.with_update("upd-f773-c"), &swapped)
        .await
        .expect_err("crashed");
    assert!(crash.to_string().contains("AfterSwap"), "{crash}");
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("left");
    assert!(lock.binary_swapped);
    assert_eq!(
        lock.prev_binary_sha256.as_deref(),
        Some(hex::encode(Sha256::digest(PREDECESSOR_BINARY)).as_str())
    );
    std::fs::write(fx.prev(), STALE).expect("prev replaced by a stale release");

    let refused = recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0")
        .expect_err("a mismatched akortd.prev is refused");
    assert!(
        matches!(refused, DaemonError::QuarantineRejected(_)),
        "{refused}"
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes(),
        "the mismatched binary was not installed"
    );
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("kept for the next boot");
    assert!(lock.db_restored && !lock.binary_restored);

    std::fs::write(fx.prev(), PREDECESSOR_BINARY).expect("real predecessor back");
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::RolledBack {
            relaunch_required: true,
            ..
        }
    ));
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert_predecessor_restored(&fx, &before);
}

/// Runs the real `akortd --update-preflight` for `update_id` with its supervisor pipe held open until it exits.
fn run_fenced_preflight(state_dir: &Path, update_id: &str) -> std::process::ExitStatus {
    let mut child = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir"])
        .arg(state_dir)
        .arg(PREFLIGHT_UPDATE_ID_ARG)
        .arg(update_id)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("run akortd");
    let supervisor_pipe = child.stdin.take();
    let status = child.wait().expect("wait");
    drop(supervisor_pipe);
    status
}

#[test]
fn an_orphaned_or_fenced_update_preflight_refuses_and_never_migrates() {
    let _serial = SERIAL.blocking_lock();
    let fx = Fixture::new("f776", "upd-f776");
    std::fs::write(fx.db(), b"").expect("a database any admitted preflight migrates");
    let schema = || schema_of(&fx.db());
    let hold = |phase: UpdateLockPhase| {
        let _ = std::fs::remove_file(fx.state_dir.join(UPDATE_LOCK_FILE));
        let mut guard =
            acquire_update_lock(&fx.state_dir, lock_state(&fx, "upd-f776", false)).expect("lock");
        guard.update(|state| state.phase = phase).expect("phase");
        guard
    };

    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "no lock at all: {status}");
    assert_eq!(schema(), 0);

    drop(hold(UpdateLockPhase::Preflight));
    assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "dead supervisor: {status}");
    assert_eq!(schema(), 0);

    let guard = hold(UpdateLockPhase::RecoveringRollback);
    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "recovery fenced it: {status}");
    assert_eq!(schema(), 0);
    drop(guard);

    let guard = hold(UpdateLockPhase::Preflight);
    let status = run_fenced_preflight(&fx.state_dir, "upd-other");
    assert!(!status.success(), "another update's preflight: {status}");
    assert_eq!(schema(), 0);

    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "it has no environment yet: {status}");
    assert_eq!(
        schema(),
        LATEST_SCHEMA_VERSION,
        "the same database migrates once the fence admits the preflight"
    );

    for path in [fx.db(), fx.sidecar("-wal"), fx.sidecar("-shm")] {
        let _ = std::fs::remove_file(path);
    }
    seed_predecessor(&fx.db(), "upd-f776");
    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(
        status.success(),
        "the live supervisor's preflight runs: {status}"
    );
    guard.clear().expect("clear");
}

#[tokio::test]
async fn cancelling_another_version_keeps_a_draining_daemon_update() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f780", "unused");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    stage_signed_candidate(&daemon, &server).await;
    let apply = apply_daemon(&daemon).await;
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;

    let mut state = updater_state(&fx.db());
    let mut other = state["staged"].clone();
    assert!(other.is_object(), "1.8.0 is staged");
    other["version"] = "1.9.0".into();
    state["available"] = other;
    put_meta(&fx.db(), UPDATER_STATE_KEY, &state.to_string());

    let cancel = |version: Option<&str>| v1::CancelUpdateRequest {
        meta: meta_for(&daemon),
        version: version.map(str::to_owned),
    };
    let receipt = daemon
        .submit(&Actor::owner(), cancel(Some("1.9.0")))
        .await
        .expect("cancel");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let after = updater_state(&fx.db());
    assert!(after["available"].is_null(), "1.9.0 is cancelled");
    assert_eq!(after["phase"], v1::UpdatePhase::Draining as i32);
    assert_eq!(after["active_update_id"], update_id.as_str());
    assert_eq!(
        after["pending_daemon_activation"]["update_id"],
        update_id.as_str()
    );
    assert_eq!(after["pending_daemon_activation"]["version"], "1.8.0");
    assert_eq!(after["staged"]["version"], "1.8.0");

    let receipt = daemon
        .submit(&Actor::owner(), cancel(None))
        .await
        .expect("cancel");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let cleared = updater_state(&fx.db());
    assert_eq!(cleared["phase"], v1::UpdatePhase::Idle as i32);
    assert!(cleared["active_update_id"].is_null());
    assert!(cleared["pending_daemon_activation"].is_null());
    drop(server);
    shutdown(daemon);
}

#[tokio::test]
async fn a_failed_dispatch_reverification_durably_fails_the_draining_update() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f785", "unused");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    stage_signed_candidate(&daemon, &server).await;
    let apply = apply_daemon(&daemon).await;
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;

    let mut state = updater_state(&fx.db());
    assert_eq!(state["phase"], v1::UpdatePhase::Draining as i32);
    state["pending_daemon_activation"]["sha256"] = "00".repeat(32).into();
    put_meta(&fx.db(), UPDATER_STATE_KEY, &state.to_string());

    let error = dispatch_pending_activation(&daemon)
        .await
        .expect_err("re-verification fails");
    assert!(error.to_string().contains("does not match"), "{error}");
    let after = updater_state(&fx.db());
    assert_eq!(
        after["phase"],
        v1::UpdatePhase::Failed as i32,
        "durably Failed"
    );
    assert!(after["active_update_id"].is_null());
    assert!(after["pending_daemon_activation"].is_null());
    assert!(after["pending_target"].is_null());
    assert!(!is_activation_locked(&fx.state_dir));
    let status = daemon
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status_of(&status),
        (Some(v1::UpdatePhase::Failed as i32), None, None)
    );
    assert_eq!(
        dispatch_pending_activation(&daemon)
            .await
            .expect("nothing left"),
        None,
        "the failed update is never dispatched again"
    );
    shutdown(daemon);
    let restarted = open_daemon(&fx.state_dir, None);
    let status = restarted
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status.phase,
        Some(v1::UpdatePhase::Failed as i32),
        "{update_id}"
    );
    drop(server);
    shutdown(restarted);
}
