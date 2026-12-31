use super::*;

fn lock_state(
    binary: &std::path::Path,
) -> akort_daemon_updater::updater::activate::UpdateLockState {
    akort_daemon_updater::updater::activate::UpdateLockState {
        schema_version: akort_daemon_updater::updater::activate::UPDATE_LOCK_SCHEMA_VERSION,
        update_id: "upd-1".into(),
        from_version: "1.0.0".into(),
        to_version: "2.0.0".into(),
        pid: 1,
        started_at_ms: 0,
        activation_committed: false,
        phase: akort_daemon_updater::updater::activate::UpdateLockPhase::Draining,
        preflight_pid: None,
        pre_update_db_path: PathBuf::new(),
        pre_update_db_sha256: None,
        pre_update_schema_version: None,
        current_binary_path: binary.to_path_buf(),
        prev_binary_path: binary.with_extension("prev"),
        candidate_binary_path: PathBuf::new(),
        binary_swapped: true,
        prev_binary_sha256: None,
        db_restored: true,
        binary_restored: true,
        handoff_path: PathBuf::new(),
        handoff_sha256: None,
        last_error: None,
    }
}

#[test]
fn a_boot_rollback_relaunches_the_recorded_install_path() {
    use akort_daemon_updater::updater::activate::BootRecovery;
    let recorded = std::env::temp_dir().join("install").join("akortd");
    assert_ne!(Some(&recorded), std::env::current_exe().ok().as_ref());
    assert_eq!(
        rolled_back_relaunch(&BootRecovery::RolledBack {
            state: lock_state(&recorded),
            relaunch_required: true,
        }),
        Some(recorded.clone())
    );
    assert_eq!(
        rolled_back_relaunch(&BootRecovery::RolledBack {
            state: lock_state(&recorded),
            relaunch_required: false,
        }),
        None
    );
    assert_eq!(rolled_back_relaunch(&BootRecovery::NormalBoot), None);
}

pub(super) fn update_runtime(
    dir: &std::path::Path,
    install_path: &std::path::Path,
) -> (UpdateRuntime, Arc<std::sync::atomic::AtomicBool>) {
    let daemon = AkortDaemon::open(DaemonConfig::new(dir)).unwrap();
    let hibernator = Arc::new(akort_daemon_harness::hibernation::Hibernator::new(
        daemon.clone(),
        akort_daemon_harness::memory::default_sampler(),
        Arc::new(akort_daemon_kernel::clock::SystemClock),
        Arc::new(akort_daemon_containment::process::ProcfsHost),
    ));
    let operator_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runtime = UpdateRuntime::new(
        daemon,
        hibernator,
        Arc::new(tokio::sync::watch::channel(false).0),
        install_path.to_path_buf(),
        operator_shutdown.clone(),
        None,
    );
    (runtime, operator_shutdown)
}

#[tokio::test]
async fn rollback_restarts_the_install_path_unless_the_operator_asked_to_stop() {
    use akort_daemon_updater::updater::activate::ActivationRuntimeHooks;
    let dir = temp_state_dir("operator-stop");
    let install = std::env::temp_dir().join("install").join("akortd");
    let (runtime, operator_shutdown) = update_runtime(&dir, &install);
    assert_eq!(runtime.current_binary_path().unwrap(), install);
    runtime.resume_after_rollback(true).await.unwrap();
    assert!(*runtime.stop.borrow());
    assert_eq!(runtime.take_restart(), Some(install.clone()));

    runtime.resume_after_rollback(true).await.unwrap();
    operator_shutdown.store(true, std::sync::atomic::Ordering::Release);
    assert_eq!(
        runtime.take_restart(),
        None,
        "SIGTERM during an activation exits instead of re-executing"
    );
    runtime
        .launch_committed_candidate(&install, &dir)
        .await
        .unwrap();
    assert_eq!(runtime.take_restart(), None);
    runtime.daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_icon_shows_an_update_through_a_rollback() {
    use akort_daemon_updater::updater::activate::ActivationRuntimeHooks;
    use akort_tray::TrayActions;
    let dir = temp_state_dir("tray-update");
    let install = dir.join("akortd");
    let (port, host) = TrayHost::new(TrayOptions {
        state_dir: dir.clone(),
        install_path: install.clone(),
        desktop_bin: None,
        managed: false,
    });
    let (mut runtime, _) = update_runtime(&dir, &install);
    let tray = host.handle();
    tray.ready(runtime.daemon.desktop());
    runtime.tray = Some(tray.clone());
    let shows = |status: &str, actions| {
        let view = port.view.borrow();
        assert_eq!((view.status.as_str(), view.actions), (status, actions));
    };
    shows("Akort · Running", TrayActions::All);
    runtime.close_admission().await.unwrap();
    shows("Akort · Updating…", TrayActions::QuitOnly);
    runtime.terminate_candidate().await.unwrap();
    shows("Akort · Updating…", TrayActions::QuitOnly);
    runtime.resume_after_rollback(false).await.unwrap();
    shows("Akort · Updating…", TrayActions::QuitOnly);
    tray.stopping();
    runtime.close_admission().await.unwrap();
    shows("Akort · Stopping…", TrayActions::None);
    runtime.daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_a_successor_learns_of_the_desktops_to_reap() {
    let handed = |desktops: Option<&str>| {
        let command = successor("akortd".as_ref(), desktops.map(OsString::from));
        let mut vars = command.get_envs();
        let var = vars.find(|(name, _)| *name == HANDOVER_ENV);
        var.expect("set or removed").1.map(OsString::from)
    };
    assert_eq!(handed(Some("7,9")), Some(OsString::from("7,9")));
    assert_eq!(handed(None), None, "an inherited value is not passed on");
}

#[tokio::test]
async fn hibernate_for_update_waits_only_on_per_session_and_skips_hosted_turns() {
    let dir = temp_state_dir("hibernate-skip-hosted");
    let install = std::env::temp_dir().join("install").join("akortd");
    let (runtime, _) = update_runtime(&dir, &install);

    runtime
        .daemon
        .host(|tx| {
            for (id, state) in [
                ("agent-hosted", akort_proto::v1::AgentState::Running),
                ("agent-direct", akort_proto::v1::AgentState::Running),
            ] {
                tx.put(akort_proto::v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    state: Some(state as i32),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let hosted_key = akort_daemon_kernel::session::SessionKey {
        agent_id: "agent-hosted".into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct".into(),
    };
    let direct_key = akort_daemon_kernel::session::SessionKey {
        agent_id: "agent-direct".into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct".into(),
    };

    let hosted_only = akort_daemon_runtime::daemon::UpdateResumeCandidates {
        per_session: Vec::new(),
        hosted: vec![hosted_key.clone()],
    };
    let started = tokio::time::Instant::now();
    runtime
        .hibernate_for_update(
            akort_proto::v1::UpdateDrainMode::WaitActiveTurns,
            &hosted_only,
            started + Duration::from_secs(10),
        )
        .await;
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "shim-hosted running turn must not block update restart"
    );

    let mixed = akort_daemon_runtime::daemon::UpdateResumeCandidates {
        per_session: vec![direct_key],
        hosted: vec![hosted_key],
    };
    let wait_started = tokio::time::Instant::now();
    runtime
        .hibernate_for_update(
            akort_proto::v1::UpdateDrainMode::WaitActiveTurns,
            &mixed,
            wait_started + Duration::from_millis(80),
        )
        .await;
    assert!(
        wait_started.elapsed() >= Duration::from_millis(70),
        "per_session running turn still waits for the drain grace"
    );

    runtime.daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
