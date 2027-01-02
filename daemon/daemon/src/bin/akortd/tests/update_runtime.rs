use super::*;

fn lock_state(
    binary: &std::path::Path,
) -> akort_daemon_updater::updater::activate::UpdateLockState {
    use akort_daemon_updater::updater::activate::{ActivationPlan, UpdateLockState};
    let plan = ActivationPlan {
        update_id: "upd-1".into(),
        version: "2.0.0".into(),
        from_version: "1.0.0".into(),
        drain_mode: akort_proto::v1::UpdateDrainMode::HibernateNow,
        drain_grace_secs: 0,
        staged_sha256: String::new(),
        artifact_path: PathBuf::new(),
        state_dir: PathBuf::new(),
    };
    let mut state = UpdateLockState::draining(&plan, binary.to_path_buf(), 0).expect("lock state");
    state.db_restored = true;
    state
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
        installed_at(install_path),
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
    for released in [false, true] {
        runtime.stop.send_replace(false);
        runtime.resume_after_rollback(released).await.unwrap();
        assert!(*runtime.stop.borrow(), "released: {released}");
        assert_eq!(runtime.take_restart(), Some(install.clone()));
    }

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
        let command = successor("akortd".as_ref(), desktops.map(OsString::from), None);
        let mut vars = command.get_envs();
        let var = vars.find(|(name, _)| *name == HANDOVER_ENV);
        var.expect("set or removed").1.map(OsString::from)
    };
    assert_eq!(handed(Some("7,9")), Some(OsString::from("7,9")));
    assert_eq!(handed(None), None, "an inherited value is not passed on");
}

#[test]
fn only_an_image_reexec_carries_a_count_and_it_keeps_the_desktops() {
    let vars = |count| {
        let command = successor("akortd".as_ref(), Some("7,9".into()), count);
        let var = |wanted: &str| {
            let mut vars = command.get_envs();
            let var = vars.find(|(name, _)| *name == wanted);
            var.expect("set or removed").1.map(OsString::from)
        };
        (var(IMAGE_REEXEC_ENV), var(HANDOVER_ENV))
    };
    let desktops = || Some(OsString::from("7,9"));
    assert_eq!(vars(Some(2)), (Some("2".into()), desktops()));
    assert_eq!(vars(None), (None, desktops()), "an update counts from 0");
}

#[tokio::test]
async fn an_activation_gets_the_fence_akortd_booted_with() {
    use akort_daemon_updater::updater::activate::{ActivationRuntimeHooks, InstallFence};
    let dir = temp_state_dir("hook-fence");
    let folder = temp_state_dir("hook-fence-bin");
    std::fs::create_dir_all(&folder).unwrap();
    let install = folder.join("akortd");
    let (mut runtime, _) = update_runtime(&dir, &install);
    let booted = InstallFence::enter(&install).expect("a free folder");
    assert!(booted.holds_in_use());
    runtime.installed.fence = booted.clone();
    let fence = runtime.install_fence().unwrap();
    assert!(Arc::ptr_eq(&fence, &booted));
    let second = InstallFence::for_binary(&install).unwrap();
    assert!(
        second.begin_update().is_err(),
        "a second fence is locked out"
    );
    drop(second);
    fence
        .begin_update()
        .expect("this akortd's own hold is no obstacle");
    fence.hand_back();
    runtime.daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&folder);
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

#[cfg(unix)]
#[tokio::test]
async fn an_update_preflight_gets_the_arguments_of_the_next_start() {
    use akort_daemon_updater::updater::activate::{
        ActivationRuntimeHooks, CANDIDATE_PREFLIGHT_ARG, UpdateLockPhase, acquire_update_lock,
    };
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_state_dir("same-args");
    let (runtime, _) = update_runtime(&dir, &dir.join("akortd"));
    let mut state = lock_state(&dir.join("akortd"));
    state.phase = UpdateLockPhase::Preflight;
    let guard = acquire_update_lock(&dir, state).expect("update lock");

    let candidate = dir.join("candidate");
    std::fs::write(
        &candidate,
        "#!/bin/sh\nprintf '%s\\0' \"$@\" >\"$0.args\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
    runtime
        .run_candidate_preflight(&candidate, &dir, "upd-1")
        .await
        .expect("the stand-in passes");

    let received = std::fs::read_to_string(dir.join("candidate.args")).unwrap();
    let received: Vec<&str> = received.split_terminator('\0').collect();
    let next = successor("akortd".as_ref(), None, None);
    let next: Vec<&str> = next.get_args().map(|arg| arg.to_str().unwrap()).collect();
    assert!(!next.is_empty(), "this test runs by its name");
    let own = [
        "--state-dir",
        dir.to_str().unwrap(),
        PREFLIGHT_UPDATE_ID_ARG,
        "upd-1",
    ];
    assert_eq!(
        received,
        [&[CANDIDATE_PREFLIGHT_ARG][..], &next, &own].concat()
    );
    guard.clear().expect("clear");
    runtime.daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
