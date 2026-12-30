//! A rollback whose predecessor database holds an updater state nobody can decode.

use super::*;

const UNDECODABLE: &str = r#"{"revision":"not a number"}"#;

/// A predecessor with an undecodable updater state and one open resume intent of `update_id`.
fn seed_undecodable(db: &Path, update_id: &str) -> Vec<Rows> {
    let before = seed_predecessor(db, update_id);
    put_meta(db, UPDATER_STATE_KEY, UNDECODABLE);
    raw(db)
        .execute(
            "INSERT INTO outbox (intent_key, kind, payload, state, created_cursor, target_kind, target_id)
             VALUES (?1, ?2, x'7b7d', 'pending', 1, 'agents', ?3)",
            params![
                storage::update_resume_intent_key(update_id, AGENT_1),
                UPDATE_RESUME_OUTBOX_KIND,
                AGENT_1
            ],
        )
        .expect("resume intent");
    before
}

fn assert_rolled_back_with_the_state_kept(fx: &Fixture, before: &[Rows], update_id: &str) {
    assert_predecessor_restored(fx, before);
    assert_eq!(
        meta(&fx.db(), UPDATER_STATE_KEY).as_deref(),
        Some(UNDECODABLE),
        "the stored bytes are kept"
    );
    assert_eq!(
        resume_outbox(&fx.db(), update_id),
        [(AGENT_1.to_owned(), "done".to_owned())],
        "its resume intents are retired"
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    assert!(!is_activation_locked(&fx.state_dir));
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

#[tokio::test]
async fn a_rollback_over_an_undecodable_state_restores_everything_and_clears_the_lock() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("undecodable", "upd-undecodable");
    let before = seed_undecodable(&fx.db(), "upd-undecodable");
    let hooks = LiveHooks::new(&fx, None, Preflight::RefuseAfterMigration);

    let error = run_activation(&fx.plan, &hooks)
        .await
        .expect_err("the preflight refuses the state");
    let error = error.to_string();
    assert!(error.contains("exit status: 1"), "{error}");
    assert!(!error.contains("rollback failed"), "{error}");
    assert_eq!(
        hooks.calls().last().map(String::as_str),
        Some("resume_after_rollback:true")
    );
    assert_rolled_back_with_the_state_kept(&fx, &before, "upd-undecodable");
}

/// The kept lock of an update whose files are back but whose rollback the predecessor has yet to record.
fn assert_handed_to_the_predecessor(fx: &Fixture) {
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("kept for the predecessor");
    assert!(lock.db_restored && lock.binary_restored && !lock.activation_committed);
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
}

/// Crashes an activation of `update_id` after its candidate migrated the database.
async fn crash_after_migration(fx: &Fixture, update_id: &str) {
    let hooks = LiveHooks::new(fx, None, Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterSwap, FaultAction::Crash);
    run_activation(&fx.with_update(update_id), &hooks)
        .await
        .expect_err("crashed");
    leave_candidate_wal(&fx.state_dir).expect("the candidate migrated before it died");
}

fn recover(fx: &Fixture, running_version: &str) -> bool {
    match recover_interrupted_update_on_boot(&fx.state_dir, running_version).expect("recover") {
        BootRecovery::RolledBack {
            relaunch_required, ..
        } => relaunch_required,
        other => panic!("expected a rollback, got {other:?}"),
    }
}

/// Boots the real `akortd`, whose version is neither side of the update, and waits a bounded time for it to exit.
async fn boot_akortd(fx: &Fixture) -> std::process::Output {
    let child = tokio::process::Command::new(AKORTD)
        .arg("--state-dir")
        .arg(&fx.state_dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(Duration::from_secs(60), child)
        .await
        .expect("akortd neither serves nor loops")
        .expect("run akortd")
}

#[tokio::test]
async fn a_candidate_that_cannot_decode_the_state_leaves_the_rollback_to_the_predecessor() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("handover", "unused");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    stage_signed_candidate(&daemon, &server).await;
    let update_id = apply_daemon(&daemon).await.result.expect("update ref").id;
    shutdown(daemon);
    seed_live_sessions(&fx.db());
    let genuine = meta(&fx.db(), UPDATER_STATE_KEY).expect("state");
    assert!(updater_state(&fx.db())["pending_daemon_activation"].is_object());

    put_meta(&fx.db(), UPDATER_STATE_KEY, UNDECODABLE);
    crash_after_migration(&fx, &update_id).await;
    assert!(recover(&fx, "2.0.0"), "the predecessor must take over");
    assert_handed_to_the_predecessor(&fx);

    // The same row as the predecessor reads it: its decoder knows the bytes the candidate's did not.
    put_meta(&fx.db(), UPDATER_STATE_KEY, &genuine);
    assert!(!recover(&fx, "1.0.0"));
    let state = updater_state(&fx.db());
    assert_eq!(state["phase"], v1::UpdatePhase::RolledBack as i32);
    assert!(state["pending_daemon_activation"].is_null() && state["active_update_id"].is_null());
    assert!(!is_activation_locked(&fx.state_dir));

    let predecessor = open_daemon(&fx.state_dir, None);
    assert_eq!(
        dispatch_pending_activation(&predecessor)
            .await
            .expect("dispatch"),
        None,
        "the rolled-back update is not dispatched again"
    );
    drop(server);
    shutdown(predecessor);
}

#[tokio::test]
async fn a_predecessor_boots_over_a_state_nobody_decodes_and_its_update_status_fails() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("undecodable-boot", "unused");
    let before = seed_undecodable(&fx.db(), "upd-undecodable-boot");
    crash_after_migration(&fx, "upd-undecodable-boot").await;
    assert!(recover(&fx, "2.0.0"));
    assert_handed_to_the_predecessor(&fx);
    assert!(!recover(&fx, "1.0.0"));
    assert_rolled_back_with_the_state_kept(&fx, &before, "upd-undecodable-boot");

    let daemon = open_daemon(&fx.state_dir, None);
    daemon
        .read_account_sources(&Actor::owner(), v1::ListAccountSourcesRequest::default())
        .await
        .expect("the daemon serves");
    dispatch_pending_activation(&daemon)
        .await
        .expect_err("nothing is dispatched");
    assert!(!is_activation_locked(&fx.state_dir));
    daemon
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect_err("the status never invents a state");
    shutdown(daemon);
}

#[tokio::test]
async fn a_relaunching_akortd_releases_the_kept_lock_to_the_restored_binary() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("relaunch", "unused");
    seed_undecodable(&fx.db(), "upd-relaunch");
    crash_after_migration(&fx, "upd-relaunch").await;
    let booted = boot_akortd(&fx).await;
    assert!(
        booted.status.success(),
        "the restored binary ran: {}",
        String::from_utf8_lossy(&booted.stderr)
    );
    assert_handed_to_the_predecessor(&fx);
    assert!(!recover(&fx, "1.0.0"), "nothing holds the lock's guard");
    assert!(!is_activation_locked(&fx.state_dir));
}

#[tokio::test]
async fn a_restored_binary_of_another_version_fails_instead_of_relaunching_forever() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("relaunch-loop", "unused");
    seed_undecodable(&fx.db(), "upd-loop");
    std::fs::write(&fx.binary, candidate_launcher()).expect("replaced while the daemon ran");
    crash_after_migration(&fx, "upd-loop").await;
    let booted = boot_akortd(&fx).await;
    let stderr = String::from_utf8_lossy(&booted.stderr);
    assert_eq!(booted.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("start akortd 1.0.0"), "{stderr}");
    assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());
}
