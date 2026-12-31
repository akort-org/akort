#[cfg(unix)]
use super::update_runtime::update_runtime;
#[cfg(unix)]
use super::*;

#[cfg(unix)]
#[test]
fn shim_binary_resolution_handles_env_invalid_and_sibling() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_state_dir("shim-resolve");
    let bin_dir = dir.join("bin");
    let empty_dir = dir.join("empty");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&empty_dir).unwrap();

    let shim = bin_dir.join(akort_shim::BINARY_NAME);
    let non_exec = dir.join("not-exec");
    let link = dir.join("shim-link");
    std::fs::write(&shim, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&non_exec, b"not executable").unwrap();
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::os::unix::fs::symlink(&shim, &link).unwrap();
    let canonical = std::fs::canonicalize(&shim).unwrap();

    let exe_with_sibling = bin_dir.join("akortd");
    let exe_without_sibling = empty_dir.join("akortd");

    assert_eq!(
        resolve_shim_binary(Some(&shim), &exe_without_sibling).unwrap(),
        Some(canonical.clone())
    );
    assert_eq!(
        resolve_shim_binary(Some(&link), &exe_without_sibling).unwrap(),
        Some(canonical.clone())
    );

    for invalid in [
        dir.join("missing-shim"),
        non_exec.clone(),
        empty_dir.clone(),
        PathBuf::new(),
    ] {
        assert!(
            resolve_shim_binary(Some(&invalid), &exe_with_sibling).is_err(),
            "invalid explicit AKORT_SHIM_BIN must fail: {}",
            invalid.display()
        );
    }

    assert_eq!(
        resolve_shim_binary(None, &exe_with_sibling).unwrap(),
        Some(canonical.clone()),
        "sibling akort-shim is discovered when env is unset"
    );
    assert_eq!(
        resolve_shim_binary(None, &exe_without_sibling).unwrap(),
        None,
        "a missing sibling resolves to no shim"
    );

    let non_exec_sibling = empty_dir.join(akort_shim::BINARY_NAME);
    std::fs::write(&non_exec_sibling, b"plain").unwrap();
    std::fs::set_permissions(&non_exec_sibling, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        resolve_shim_binary(None, &exe_without_sibling).unwrap(),
        None,
        "non-executable sibling is ignored"
    );

    let parsed = parse(
        args(&["--state-dir", S_DIR]),
        env(&[(akort_shim::ENV_SHIM_BIN, shim.to_str().unwrap())]),
    )
    .unwrap();
    let resolved =
        resolve_shim_binary(parsed.shim_binary.as_deref(), &exe_without_sibling).unwrap();
    let settings = provider_settings(&Args {
        shim_binary: resolved.clone(),
        ..parsed
    });
    assert_eq!(settings.shim_binary, resolved);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_release_build_refuses_to_start_without_a_shim_and_a_debug_build_warns() {
    let exe = std::path::Path::new("/opt/akort/bin/akortd");
    let sibling = "/opt/akort/bin/akort-shim";

    let refusal = check_shim_present(None, exe, false).unwrap_err();
    assert!(refusal.contains("AKORT_SHIM_BIN"), "{refusal}");
    assert!(refusal.contains(sibling), "{refusal}");

    let warning = check_shim_present(None, exe, true)
        .unwrap()
        .expect("a debug build warns");
    assert!(warning.contains("AKORT_SHIM_BIN"), "{warning}");
    assert!(warning.contains(sibling), "{warning}");
    assert!(warning.contains("debug build"), "{warning}");

    for debug_build in [false, true] {
        assert_eq!(
            check_shim_present(Some(std::path::Path::new(sibling)), exe, debug_build),
            Ok(None)
        );
    }
}

#[cfg(unix)]
#[test]
fn an_update_preflight_and_a_start_share_the_shim_rule() {
    let dir = temp_state_dir("shim-rule");
    let exe = dir.join("akortd");
    let missing = dir.join("missing-shim");
    for flags in [
        &["--state-dir", S_DIR][..],
        &["--state-dir", S_DIR, "--update-preflight"][..],
    ] {
        let parsed = || parse(args(flags), no_env).expect("parse");
        let refusal = require_shim(parsed(), &exe, false)
            .err()
            .expect("a release build refuses a missing shim");
        assert!(refusal.contains("AKORT_SHIM_BIN"), "{flags:?}: {refusal}");
        assert!(require_shim(parsed(), &exe, true).is_ok(), "{flags:?}");

        for debug_build in [false, true] {
            let invalid = Args {
                shim_binary: Some(missing.clone()),
                ..parsed()
            };
            assert!(
                require_shim(invalid, &exe, debug_build).is_err(),
                "{flags:?}: an invalid AKORT_SHIM_BIN is refused in every build"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn mock_handle(
    agent_id: &str,
    state: akort_daemon_kernel::session::HandleState,
    uri: Option<String>,
) -> akort_daemon_kernel::session::SessionHandle {
    akort_daemon_kernel::session::SessionHandle {
        key: akort_daemon_kernel::session::SessionKey {
            agent_id: agent_id.to_owned(),
            harness_key: "claude".to_owned(),
            provider_key: "anthropic".to_owned(),
            account_key: "acct".to_owned(),
        },
        external_session_id: None,
        state,
        process_gen: 1,
        session_gen: 1,
        resume_attempt_id: None,
        launch_marker: akort_daemon_kernel::session::LaunchMarker::Running,
        control_channel_uri: uri,
        process_group_token: None,
        session_bind_token: Some("tok".to_owned()),
        last_delivered_ordinal: 0,
        last_activity_ms: 0,
        checkpoint_ref: None,
    }
}

#[cfg(unix)]
fn mock_status_with(
    mode: akort_shim::StdioMode,
    label: &str,
    shim_pid: u32,
) -> akort_shim::ShimFrame {
    akort_shim::ShimFrame::Status {
        version: akort_shim::PROTOCOL_VERSION,
        mode,
        shim_pid,
        child_pid: Some(shim_pid.saturating_add(1)),
        child_alive: true,
        attached: false,
        bind_token: "tok".to_owned(),
        label: label.to_owned(),
        exited: None,
    }
}

#[cfg(unix)]
fn mock_status(mode: akort_shim::StdioMode) -> akort_shim::ShimFrame {
    mock_status_with(mode, "mock", std::process::id())
}

#[cfg(unix)]
#[tokio::test]
async fn boot_orphan_reaper_preserves_non_terminal_skips_inherit_unlinks_stale_and_reaps_pipe() {
    use akort_daemon_kernel::session::HandleState;
    use akort_shim::proto::{read_client_frame, write_shim_frame};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akr-{}", &id[24..]));
    let shims_dir = root.join(akort_shim::SHIMS_DIR);
    std::fs::create_dir_all(&shims_dir).unwrap();

    let non_terminal_states = [
        ("warm", HandleState::Warm),
        ("hibernating", HandleState::Hibernating),
        ("resuming", HandleState::Resuming),
        ("hold", HandleState::RecoveryHold),
    ];
    let mut handles = Vec::new();
    let preserved_hits = Arc::new(AtomicUsize::new(0));
    let mut bg_tasks = Vec::new();
    for (label, state) in non_terminal_states {
        let sid = akort_shim::ShimId::new();
        let sock = akort_shim::socket_path(&root, &sid).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let hits = preserved_hits.clone();
        bg_tasks.push(tokio::spawn(async move {
            if listener.accept().await.is_ok() {
                hits.fetch_add(1, Ordering::SeqCst);
            }
        }));
        handles.push(mock_handle(label, state, Some(akort_shim::shim_uri(&sid))));
    }

    let hibernated_id = akort_shim::ShimId::new();
    let closed_id = akort_shim::ShimId::new();
    handles.push(mock_handle(
        "hibernated",
        HandleState::Hibernated,
        Some(akort_shim::shim_uri(&hibernated_id)),
    ));
    handles.push(mock_handle(
        "closed",
        HandleState::Closed,
        Some(akort_shim::shim_uri(&closed_id)),
    ));
    let preserved = preserved_shim_ids(&handles);
    assert_eq!(preserved.len(), 4);
    assert!(!preserved.contains(&hibernated_id));
    assert!(!preserved.contains(&closed_id));

    let inherit_id = akort_shim::ShimId::new();
    let inherit_sock = akort_shim::socket_path(&root, &inherit_id).unwrap();
    let inherit_listener = tokio::net::UnixListener::bind(&inherit_sock).unwrap();
    let inherit_shutdowns = Arc::new(AtomicUsize::new(0));
    let inherit_shutdowns_task = inherit_shutdowns.clone();
    bg_tasks.push(tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = inherit_listener.accept().await else {
                break;
            };
            match read_client_frame(&mut stream).await {
                Ok(Some(akort_shim::ClientFrame::Inspect)) => {
                    let _ =
                        write_shim_frame(&mut stream, &mock_status(akort_shim::StdioMode::Inherit))
                            .await;
                }
                Ok(Some(akort_shim::ClientFrame::AdminShutdown)) => {
                    inherit_shutdowns_task.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }
    }));

    let pipe_sock = akort_shim::socket_path(&root, &hibernated_id).unwrap();
    let pipe_listener = tokio::net::UnixListener::bind(&pipe_sock).unwrap();
    let pipe_shutdowns = Arc::new(AtomicUsize::new(0));
    let pipe_shutdowns_task = pipe_shutdowns.clone();
    let pipe_task = tokio::spawn(async move {
        let (mut s1, _) = pipe_listener.accept().await.unwrap();
        assert_eq!(
            read_client_frame(&mut s1).await.unwrap(),
            Some(akort_shim::ClientFrame::Inspect)
        );
        write_shim_frame(&mut s1, &mock_status(akort_shim::StdioMode::Pipe))
            .await
            .unwrap();
        let (mut s2, _) = pipe_listener.accept().await.unwrap();
        assert_eq!(
            read_client_frame(&mut s2).await.unwrap(),
            Some(akort_shim::ClientFrame::AdminShutdown)
        );
        pipe_shutdowns_task.fetch_add(1, Ordering::SeqCst);
        write_shim_frame(
            &mut s2,
            &akort_shim::ShimFrame::Exited {
                seq: 1,
                exit: akort_shim::ExitStatusInfo {
                    code: Some(0),
                    signal: None,
                },
            },
        )
        .await
        .unwrap();
    });

    let eof_sock = akort_shim::socket_path(&root, &closed_id).unwrap();
    let eof_listener = tokio::net::UnixListener::bind(&eof_sock).unwrap();
    let eof_task = tokio::spawn(async move {
        let (mut s1, _) = eof_listener.accept().await.unwrap();
        assert_eq!(
            read_client_frame(&mut s1).await.unwrap(),
            Some(akort_shim::ClientFrame::Inspect)
        );
        write_shim_frame(&mut s1, &mock_status(akort_shim::StdioMode::Pipe))
            .await
            .unwrap();
        let (mut s2, _) = eof_listener.accept().await.unwrap();
        assert_eq!(
            read_client_frame(&mut s2).await.unwrap(),
            Some(akort_shim::ClientFrame::AdminShutdown)
        );
        // Mid-frame EOF (2 bytes of a 4-byte length prefix) must be treated as shutdown success.
        let _ = s2.write_all(&[0x04, 0x00]).await;
        drop(s2);
    });

    let stale_id = akort_shim::ShimId::new();
    let stale_sock = akort_shim::socket_path(&root, &stale_id).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&stale_sock).unwrap());
    assert!(stale_sock.exists());

    let wedged_id = akort_shim::ShimId::new();
    let wedged_sock = akort_shim::socket_path(&root, &wedged_id).unwrap();
    let wedged_listener = tokio::net::UnixListener::bind(&wedged_sock).unwrap();
    bg_tasks.push(tokio::spawn(async move {
        let Ok((_held, _)) = wedged_listener.accept().await else {
            return;
        };
        std::future::pending::<()>().await;
    }));

    let started = tokio::time::Instant::now();
    let boot_handles = akort_daemon_harness::shim_reaper::BootHandles::new(&root, &handles);
    let summary = reap_orphan_shims_with(
        &root,
        &preserved,
        &boot_handles,
        Duration::from_secs(2),
        Duration::from_millis(150),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "bounded timeout prevents wedged shim from hanging boot"
    );
    assert_eq!(
        summary,
        ShimReapSummary {
            preserved: 4,
            skipped_inherit: 1,
            reaped: 2,
            unlinked_stale: 1,
            failed: 1,
            timed_out: false,
        }
    );
    assert_eq!(preserved_hits.load(Ordering::SeqCst), 0);
    assert_eq!(inherit_shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(pipe_shutdowns.load(Ordering::SeqCst), 1);
    assert!(!stale_sock.exists(), "stale socket was unlinked");

    pipe_task.await.unwrap();
    eof_task.await.unwrap();
    for task in bg_tasks {
        task.abort();
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn boot_orphan_reaper_enforces_total_time_budget_across_many_wedged_shims() {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akb-{}", &id[24..]));
    let shims_dir = root.join(akort_shim::SHIMS_DIR);
    std::fs::create_dir_all(&shims_dir).unwrap();

    let mut bg_tasks = Vec::new();
    for _ in 0..(SHIM_SWEEP_CONCURRENCY + 2) {
        let sid = akort_shim::ShimId::new();
        let sock = akort_shim::socket_path(&root, &sid).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        bg_tasks.push(tokio::spawn(async move {
            let Ok((_held, _)) = listener.accept().await else {
                return;
            };
            std::future::pending::<()>().await;
        }));
    }

    let started = tokio::time::Instant::now();
    let boot_handles = akort_daemon_harness::shim_reaper::BootHandles::new(&root, &[]);
    let summary = reap_orphan_shims_with(
        &root,
        &std::collections::BTreeSet::new(),
        &boot_handles,
        Duration::from_millis(120),
        Duration::from_millis(500),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "total budget bounds N wedged sockets instead of waiting N/concurrency * rpc_timeout"
    );
    assert!(summary.timed_out);

    for task in bg_tasks {
        task.abort();
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn operator_stop_sweep_gates_on_update_state_and_sweeps_within_budget() {
    use akort_daemon_updater::updater::activate::ActivationRuntimeHooks;
    use akort_shim::proto::{read_client_frame, write_shim_frame};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    let dir = temp_state_dir("op-stop-gate");
    let install = std::env::temp_dir().join("install").join("akortd");
    let (runtime, operator_shutdown) = update_runtime(&dir, &install);

    assert!(!runtime.should_sweep_shims_on_stop(None));
    operator_shutdown.store(true, Ordering::Release);
    assert!(runtime.should_sweep_shims_on_stop(None));
    assert!(!runtime.should_sweep_shims_on_stop(Some(&install)));
    runtime.close_admission().await.unwrap();
    assert!(
        !runtime.should_sweep_shims_on_stop(None),
        "pending update activation suppresses operator-stop shim sweep"
    );
    runtime.daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);

    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/aks-{}", &id[24..]));
    let shims_dir = root.join(akort_shim::SHIMS_DIR);
    std::fs::create_dir_all(&shims_dir).unwrap();

    let swept_count = Arc::new(AtomicUsize::new(0));
    let mut servers = Vec::new();
    for mid_eof in [false, true] {
        let sid = akort_shim::ShimId::new();
        let sock = akort_shim::socket_path(&root, &sid).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let count = swept_count.clone();
        servers.push(tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut stream).await.unwrap(),
                Some(akort_shim::ClientFrame::AdminShutdown)
            );
            count.fetch_add(1, Ordering::SeqCst);
            if mid_eof {
                let _ = stream.write_all(&[0x01]).await;
            } else {
                write_shim_frame(
                    &mut stream,
                    &akort_shim::ShimFrame::Exited {
                        seq: 1,
                        exit: akort_shim::ExitStatusInfo {
                            code: Some(0),
                            signal: None,
                        },
                    },
                )
                .await
                .unwrap();
            }
        }));
    }

    let stale_sock = akort_shim::socket_path(&root, &akort_shim::ShimId::new()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&stale_sock).unwrap());

    let wedged_sock = akort_shim::socket_path(&root, &akort_shim::ShimId::new()).unwrap();
    let wedged_listener = tokio::net::UnixListener::bind(&wedged_sock).unwrap();
    let wedged_task = tokio::spawn(async move {
        let Ok((_held, _)) = wedged_listener.accept().await else {
            return;
        };
        std::future::pending::<()>().await;
    });

    let started = tokio::time::Instant::now();
    let summary = sweep_shims_on_operator_stop_with(
        &root,
        Duration::from_millis(200),
        Duration::from_millis(120),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(summary.swept, 2);
    assert_eq!(summary.unlinked_stale, 1);
    assert_eq!(summary.failed, 1);
    assert_eq!(swept_count.load(Ordering::SeqCst), 2);
    assert!(!stale_sock.exists());

    for task in servers {
        task.await.unwrap();
    }
    wedged_task.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn write_host_record(
    state: &std::path::Path,
    provider: &str,
    instance: &str,
    agent: &str,
    pid: u32,
) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let folder = state.join(provider).join(instance);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let record = match provider {
        "codex" => {
            serde_json::json!({ "agent_id": agent, "pid": pid, "codex_home": "/moved/away" })
        }
        _ => serde_json::json!({
            "agent_id": agent,
            "launcher": { "pid": pid, "start_identity": "s" },
        }),
    };
    let file = folder.join("host.json");
    std::fs::write(&file, record.to_string().as_bytes()).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn boot_orphan_reaper_decides_inherit_host_shims() {
    use akort_daemon_harness::shim_reaper::BootHandles;
    use akort_daemon_kernel::session::HandleState;
    use akort_shim::proto::{read_client_frame, write_shim_frame};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SHIM_PID: u32 = 4242;
    const ORPHAN_INSTANCE: &str = "0197-orphan";
    const NAMED_INSTANCE: &str = "0197-named";

    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/aki-{}", &id[24..]));
    let shims_dir = root.join(akort_shim::SHIMS_DIR);
    std::fs::create_dir_all(&shims_dir).unwrap();

    write_host_record(&root, "codex", ORPHAN_INSTANCE, "a1", SHIM_PID);
    write_host_record(&root, "codex", NAMED_INSTANCE, "a1", SHIM_PID);

    let handles = vec![mock_handle(
        "a1",
        HandleState::Hibernated,
        Some(format!("unix:///run/a1/cx/abc/app.sock#{NAMED_INSTANCE}")),
    )];
    let preserved = preserved_shim_ids(&handles);
    let boot_handles = BootHandles::new(&root, &handles);

    let orphan_sock = akort_shim::socket_path(&root, &akort_shim::ShimId::new()).unwrap();
    let orphan_listener = tokio::net::UnixListener::bind(&orphan_sock).unwrap();
    let orphan_shutdowns = Arc::new(AtomicUsize::new(0));
    let orphan_shutdowns_task = orphan_shutdowns.clone();
    let orphan_task = tokio::spawn(async move {
        let (mut s1, _) = orphan_listener.accept().await.unwrap();
        assert_eq!(
            read_client_frame(&mut s1).await.unwrap(),
            Some(akort_shim::ClientFrame::Inspect)
        );
        write_shim_frame(
            &mut s1,
            &mock_status_with(
                akort_shim::StdioMode::Inherit,
                &format!("codex:a1:{ORPHAN_INSTANCE}"),
                SHIM_PID,
            ),
        )
        .await
        .unwrap();
        let (mut s2, _) = orphan_listener.accept().await.unwrap();
        assert_eq!(
            read_client_frame(&mut s2).await.unwrap(),
            Some(akort_shim::ClientFrame::AdminShutdown)
        );
        orphan_shutdowns_task.fetch_add(1, Ordering::SeqCst);
        write_shim_frame(
            &mut s2,
            &akort_shim::ShimFrame::Exited {
                seq: 1,
                exit: akort_shim::ExitStatusInfo {
                    code: Some(0),
                    signal: None,
                },
            },
        )
        .await
        .unwrap();
    });

    let mut bg_tasks = Vec::new();
    let mut kept_shutdowns = Vec::new();
    for label in [format!("codex:a1:{NAMED_INSTANCE}"), "unknown-label".into()] {
        let sock = akort_shim::socket_path(&root, &akort_shim::ShimId::new()).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let shutdowns = Arc::new(AtomicUsize::new(0));
        kept_shutdowns.push(shutdowns.clone());
        bg_tasks.push(tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                match read_client_frame(&mut stream).await {
                    Ok(Some(akort_shim::ClientFrame::Inspect)) => {
                        let _ = write_shim_frame(
                            &mut stream,
                            &mock_status_with(akort_shim::StdioMode::Inherit, &label, SHIM_PID),
                        )
                        .await;
                    }
                    Ok(Some(akort_shim::ClientFrame::AdminShutdown)) => {
                        shutdowns.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        }));
    }

    let started = tokio::time::Instant::now();
    let summary = reap_orphan_shims_with(
        &root,
        &preserved,
        &boot_handles,
        Duration::from_secs(2),
        Duration::from_millis(200),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        summary,
        ShimReapSummary {
            preserved: 0,
            skipped_inherit: 2,
            reaped: 1,
            unlinked_stale: 0,
            failed: 0,
            timed_out: false,
        }
    );
    assert_eq!(orphan_shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(kept_shutdowns[0].load(Ordering::SeqCst), 0);
    assert_eq!(kept_shutdowns[1].load(Ordering::SeqCst), 0);

    tokio::time::timeout(Duration::from_secs(2), orphan_task)
        .await
        .expect("orphan shim task completes within timeout")
        .unwrap();
    for task in bg_tasks {
        task.abort();
    }
    let _ = std::fs::remove_dir_all(&root);
}
