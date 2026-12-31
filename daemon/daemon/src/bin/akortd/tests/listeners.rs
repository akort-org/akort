use super::*;

#[tokio::test]
async fn bad_config_fails_before_any_state_is_created() {
    let ca = temp_state_dir("bad-ca").with_extension("pem");
    std::fs::write(&ca, b"not a certificate").unwrap();
    let ca = ca.to_string_lossy().into_owned();
    let cases: [(&str, Vec<&str>); 3] = [
        (
            "bad --coord-ca",
            vec!["--coord-url", "https://relay.example", "--coord-ca", &ca],
        ),
        ("non-loopback plaintext", vec!["--listen", "0.0.0.0:0"]),
        (
            "work root without lanes",
            vec!["--mesh-work-root", "/tmp/akortd-wr"],
        ),
    ];
    for (label, extra) in cases {
        let dir = temp_state_dir("precheck");
        let state_dir = dir.to_string_lossy().into_owned();
        let mut raw = vec!["--state-dir", state_dir.as_str()];
        raw.extend(extra);
        let parsed = parse(args(&raw), no_env).expect("parse");
        let providers = providers_of(&parsed);
        assert!(
            run(parsed, providers, test_install_path(), None)
                .await
                .is_err(),
            "{label}"
        );
        assert!(
            !dir.exists(),
            "{label} created the state dir (DB, akortd.lock, session.token or sockets)"
        );
    }
    let _ = std::fs::remove_file(&ca);
}

#[cfg(unix)]
#[tokio::test]
async fn tcp_binds_before_any_ipc_socket() {
    let dir = temp_state_dir("tcp-first");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    // A directory at the socket path makes a UDS-first bind fail with a different error.
    std::fs::create_dir(dir.join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE)).unwrap();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let failed = bind_listeners(&daemon, &dir, Some(occupied.local_addr().unwrap()), None)
        .await
        .err()
        .expect("the TCP port is taken");
    assert!(failed.contains("cannot listen"), "{failed}");
    assert!(!dir.join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE).exists());
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn socket_files_never_unlink_a_successors_replacement() {
    let dir = temp_state_dir("inode");
    std::fs::create_dir_all(&dir).unwrap();
    let ours = dir.join("ours.sock");
    let replaced = dir.join("replaced.sock");
    std::fs::write(&ours, b"").unwrap();
    std::fs::write(&replaced, b"").unwrap();
    let mut sockets = SocketFiles::default();
    sockets.track(ours.clone()).expect("identity");
    sockets.track(replaced.clone()).expect("identity");
    let successor = dir.join("successor.sock");
    std::fs::write(&successor, b"successor").unwrap();
    std::fs::rename(&successor, &replaced).unwrap();
    drop(sockets);
    assert!(!ours.exists(), "our own socket file is removed");
    assert!(
        replaced.exists(),
        "a successor's file at the same path survives"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn update_preflight_checks_the_database_without_boot_side_effects() {
    let dir = temp_state_dir("preflight");
    let state_dir = dir.to_string_lossy().into_owned();
    let preflight = parse(
        args(&["--state-dir", &state_dir, "--update-preflight"]),
        no_env,
    )
    .expect("parse");
    assert!(
        run_update_preflight(&preflight, &|| true).is_err(),
        "no database is a failed preflight"
    );
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    daemon.shutdown();
    drop(daemon);
    for file in [
        akort_daemon_kernel::ipc::SESSION_TOKEN_FILE,
        akort_daemon_kernel::ipc::BRIDGE_TOKEN_FILE,
    ] {
        let _ = std::fs::remove_file(dir.join(file));
    }
    run_update_preflight(&preflight, &|| true).expect("a healthy database passes");
    for file in [
        akort_daemon_kernel::ipc::SESSION_TOKEN_FILE,
        akort_daemon_kernel::ipc::BRIDGE_TOKEN_FILE,
        akort_daemon_kernel::ipc::UNIX_SOCKET_FILE,
        akort_daemon_mcp::mcp::MCP_SOCKET_FILE,
    ] {
        assert!(!dir.join(file).exists(), "preflight wrote {file}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn a_listener_failure_starts_nothing_and_leaves_no_socket_files() {
    let dir = PathBuf::from("/tmp").join(format!(
        "akortd-listen-{}",
        &uuid::Uuid::now_v7().simple().to_string()[20..]
    ));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    let sockets = [
        dir.join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE),
        dir.join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE),
    ];
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = occupied.local_addr().unwrap();
    for (label, listen, listen_tls) in [
        (
            "non-loopback plaintext",
            Some("0.0.0.0:0".parse().unwrap()),
            None,
        ),
        ("TCP bind", Some(taken), None),
        ("TLS bind", None, Some(taken)),
    ] {
        let failed = bind_listeners(&daemon, &dir, listen, listen_tls).await;
        assert!(failed.is_err(), "{label}");
        for path in &sockets {
            assert!(!path.exists(), "{label} left {}", path.display());
        }
    }
    let listeners = bind_listeners(&daemon, &dir, Some("127.0.0.1:0".parse().unwrap()), None)
        .await
        .expect("a failed attempt holds nothing, so a retry binds");
    assert!(sockets.iter().all(|path| path.exists()));
    drop(listeners);
    assert!(sockets.iter().all(|path| !path.exists()));
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn run_fails_on_a_listener_bind_and_leaves_nothing_running() {
    let dir = PathBuf::from("/tmp").join(format!(
        "akortd-run-listen-{}",
        &uuid::Uuid::now_v7().simple().to_string()[20..]
    ));
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = occupied.local_addr().unwrap().to_string();
    let state_dir = dir.to_string_lossy().into_owned();
    let parsed = parse(
        args(&["--state-dir", &state_dir, "--listen", &taken]),
        no_env,
    )
    .expect("parse");
    let providers = providers_of(&parsed);
    let metrics = tokio::runtime::Handle::current().metrics();
    let alive_before = metrics.num_alive_tasks();
    let failed = run(parsed, providers, test_install_path(), None).await;
    assert!(
        matches!(&failed, Err(StartupError::Failed(message)) if message.contains("cannot listen")),
        "{failed:?}"
    );
    assert_eq!(
        metrics.num_alive_tasks(),
        alive_before,
        "a listener failure leaves no pre-boot task alive"
    );
    for file in [
        akort_daemon_kernel::ipc::UNIX_SOCKET_FILE,
        akort_daemon_mcp::mcp::MCP_SOCKET_FILE,
    ] {
        assert!(!dir.join(file).exists(), "run left {file}");
    }
    // Reopening proves the failed run released the state lock with no pre-boot task holding the daemon.
    let reopened = AkortDaemon::open(DaemonConfig::new(&dir)).expect("state released");
    reopened.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_overlapping_mesh_work_root_fails_before_the_state_dir_exists() {
    for nested in [true, false] {
        let dir = temp_state_dir("overlap");
        let state_dir = dir.to_string_lossy().into_owned();
        let root = if nested {
            dir.join("work")
        } else {
            dir.parent().expect("temp parent").to_path_buf()
        };
        let root = root.to_string_lossy().into_owned();
        let parsed = parse(
            args(&[
                "--state-dir",
                &state_dir,
                "--mesh-lanes",
                "--mesh-work-root",
                &root,
            ]),
            no_env,
        )
        .expect("parse");
        assert!(
            matches!(validate_startup_config(&parsed), Err(StartupError::Usage(message)) if message.contains("overlaps")),
            "nested={nested}"
        );
        let providers = providers_of(&parsed);
        assert!(
            run(parsed, providers, test_install_path(), None)
                .await
                .is_err()
        );
        assert!(
            !dir.exists(),
            "an overlapping work root created the state dir or akortd.lock"
        );
    }
    let disjoint = temp_state_dir("disjoint");
    assert!(!paths_overlap(
        &temp_state_dir("state"),
        &disjoint.join("work")
    ));
}

#[cfg(unix)]
#[test]
fn socket_files_fail_closed_without_an_identity_and_never_unlink_a_mismatch() {
    let dir = temp_state_dir("inode-closed");
    std::fs::create_dir_all(&dir).unwrap();
    let mut sockets = SocketFiles::default();
    assert!(
        sockets.track(dir.join("vanished.sock")).is_err(),
        "a socket without a (dev, ino) is refused"
    );
    assert!(sockets.0.is_empty(), "nothing is tracked by path alone");
    let ours = dir.join("ours.sock");
    std::fs::write(&ours, b"").unwrap();
    sockets.track(ours.clone()).expect("identity");
    std::fs::remove_file(&ours).unwrap();
    std::fs::write(&ours, b"successor").unwrap();
    drop(sockets);
    assert!(ours.exists(), "a file with another inode is never unlinked");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_preflight_with_an_update_id_runs_only_under_its_live_supervisor() {
    let id_arg = akort_daemon_updater::updater::activate::PREFLIGHT_UPDATE_ID_ARG;
    assert!(
        parse(args(&["--state-dir", S_DIR, id_arg, "upd-1"]), no_env).is_err(),
        "{id_arg} needs --update-preflight"
    );
    assert!(
        parse(
            args(&["--state-dir", S_DIR, "--update-preflight", id_arg, " "]),
            no_env
        )
        .is_err()
    );
    let standalone =
        parse(args(&["--state-dir", S_DIR, "--update-preflight"]), no_env).expect("parse");
    assert_eq!(standalone.preflight_update_id, None);

    let dir = temp_state_dir("preflight-fence");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    daemon.shutdown();
    drop(daemon);
    let state_dir = dir.to_string_lossy().into_owned();
    let fenced = parse(
        args(&[
            "--state-dir",
            &state_dir,
            "--update-preflight",
            id_arg,
            "upd-1",
        ]),
        no_env,
    )
    .expect("parse");
    assert_eq!(fenced.preflight_update_id.as_deref(), Some("upd-1"));
    let before = std::fs::read(dir.join(akort_daemon_kernel::storage::DATABASE_FILE)).unwrap();
    let orphaned = run_update_preflight(&fenced, &|| true).expect_err("no supervisor");
    assert!(
        matches!(&orphaned, StartupError::Failed(message) if message.contains("no live update supervisor")),
        "{orphaned:?}"
    );
    assert!(
        run_update_preflight(&fenced, &|| false).is_err(),
        "a closed supervisor pipe aborts the preflight"
    );
    assert_eq!(
        std::fs::read(dir.join(akort_daemon_kernel::storage::DATABASE_FILE)).unwrap(),
        before,
        "a fenced-out preflight never touches the database"
    );
    let standalone = parse(
        args(&["--state-dir", &state_dir, "--update-preflight"]),
        no_env,
    )
    .expect("parse");
    run_update_preflight(&standalone, &|| false).expect("standalone needs no supervisor");
    let _ = std::fs::remove_dir_all(&dir);
}
