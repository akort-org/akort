use super::*;

#[test]
fn the_akortd_update_preflight_passes_a_current_db_without_tokens_or_sockets() {
    let _serial = SERIAL.blocking_lock();
    let root = TempDir::new("preflight-bin");
    let state_dir = root.0.join("state");
    akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
    let db = state_dir.join(DATABASE_FILE);
    let before = seed_predecessor(&db, "upd-bin");
    let files = listing(&state_dir);

    let status = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir"])
        .arg(&state_dir)
        .stdin(std::process::Stdio::null())
        .status()
        .expect("run akortd");
    assert!(status.success(), "{status}");
    assert_eq!(
        predecessor_rows(&read_only(&db)),
        before,
        "schema, checksums and rows are untouched"
    );
    assert_eq!(
        listing(&state_dir),
        with_state_lock(files),
        "no file appears"
    );
    assert!(!state_dir.join(SESSION_TOKEN_FILE).exists());
    assert_no_runtime_artifacts(&state_dir);

    let missing = root.0.join("missing");
    let status = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir"])
        .arg(&missing)
        .status()
        .expect("run akortd");
    assert_eq!(
        status.code(),
        Some(1),
        "a missing database fails the preflight"
    );
    assert!(
        !missing.join(DATABASE_FILE).exists(),
        "and is never created"
    );

    let status = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir", ""])
        .status()
        .expect("run akortd");
    assert_eq!(
        status.code(),
        Some(2),
        "an empty --state-dir is a usage error"
    );
}

#[test]
fn an_undecodable_updater_state_fails_the_akortd_update_preflight() {
    let _serial = SERIAL.blocking_lock();
    let root = TempDir::new("preflight-state");
    let state_dir = root.0.join("state");
    akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
    let db = state_dir.join(DATABASE_FILE);
    let before = seed_predecessor(&db, "upd-state");
    let genuine = meta(&db, UPDATER_STATE_KEY).expect("state");
    let preflight = || {
        std::process::Command::new(AKORTD)
            .args(["--update-preflight", "--state-dir"])
            .arg(&state_dir)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run akortd")
    };

    let undecodable = r#"{"revision":"quoted-secret"}"#;
    put_meta(&db, UPDATER_STATE_KEY, undecodable);
    let refused = preflight();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(UPDATER_STATE_KEY), "{stderr}");
    assert!(!stderr.contains("quoted-secret"), "{stderr}");
    assert_eq!(meta(&db, UPDATER_STATE_KEY).as_deref(), Some(undecodable));
    assert_eq!(predecessor_rows(&read_only(&db)), before);

    put_meta(&db, UPDATER_STATE_KEY, &genuine);
    let passed = preflight();
    assert!(
        passed.status.success(),
        "{}",
        String::from_utf8_lossy(&passed.stderr)
    );
}

#[tokio::test]
async fn a_pre_release_database_is_refused_by_the_candidate_and_rolled_back() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("pre-release", "upd-pre-release");
    seed_predecessor(&fx.db(), "upd-pre-release");
    record_pre_release_migrations(&fx.db());
    let before = predecessor_rows(&read_only(&fx.db()));
    let stderr_path = fx.root.0.join("preflight.err");
    let artifact = fx.root.0.join("candidate.bin");
    std::fs::write(
        &artifact,
        format!(
            "#!/bin/sh\nexec '{AKORTD}' \"$@\" 2>'{}'\n",
            stderr_path.display()
        ),
    )
    .expect("artifact");
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

    let error = run_activation(&fx.with_artifact(artifact), &hooks)
        .await
        .expect_err("the preflight refuses the database");
    assert!(error.to_string().contains("exit status: 1"), "{error}");
    let stderr = std::fs::read_to_string(&stderr_path).expect("stderr");
    for part in ["pre-release", "reset", DATABASE_FILE] {
        assert!(stderr.contains(part), "{part}: {stderr}");
    }
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ],
        "never launched"
    );
    assert_eq!(
        predecessor_rows(&read_only(&fx.db())),
        before,
        "the pre-release database is back as it was"
    );
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
}

#[tokio::test]
async fn a_real_release_tar_gz_installs_its_extracted_akortd_and_preflights_it() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f771-targz", "upd-targz");
    seed_predecessor(&fx.db(), "upd-targz");
    let args_path = fx.root.0.join("preflight.args");
    let launcher = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >'{}'\nexec '{AKORTD}' \"$@\"\n",
        args_path.display()
    );
    let mut members = vec![("akortd", launcher.as_bytes())];
    members.extend(sibling_members());
    let archive = release_tar_gz(&fx.root.0, &members);
    assert_eq!(
        &std::fs::read(&archive).expect("archive")[..2],
        [0x1f, 0x8b],
        "the staged artifact is a gzip archive"
    );
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass).with_launcher(&launcher);

    run_activation(&fx.with_artifact(archive.clone()), &hooks)
        .await
        .expect("the archive activation commits");
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "launch",
        ]
    );
    let installed = std::fs::read(&fx.binary).expect("binary");
    assert_eq!(installed, launcher.as_bytes(), "akortd, not the archive");
    assert_ne!(installed, std::fs::read(&archive).expect("archive"));
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&fx.binary)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), PREDECESSOR_BINARY);
    assert_eq!(schema_of(&fx.db()), LATEST_SCHEMA_VERSION);
    let args = std::fs::read_to_string(&args_path).expect("the extracted akortd ran");
    let state_dir = fx.state_dir.display().to_string();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "--update-preflight",
            "--state-dir",
            state_dir.as_str(),
            PREFLIGHT_UPDATE_ID_ARG,
            "upd-targz",
        ]
    );
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("committed lock");
    assert!(lock.activation_committed && lock.binary_swapped);
}

#[tokio::test]
async fn a_candidate_that_cannot_use_its_shim_is_rolled_back_before_the_commit() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("bad-shim", "upd-shim");
    let before = seed_predecessor(&fx.db(), "upd-shim");
    let shim = fx.root.0.join("missing-shim");
    let artifact = fx.root.0.join("bad-shim.bin");
    let launcher = format!(
        "#!/bin/sh\nexport AKORT_SHIM_BIN='{}'\nexec '{AKORTD}' \"$@\" 2>'{}'\n",
        shim.display(),
        fx.root.0.join("preflight.err").display()
    );
    std::fs::write(&artifact, launcher).expect("artifact");
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

    let error = run_activation(&fx.with_artifact(artifact), &hooks)
        .await
        .expect_err("the preflight refuses the shim");
    assert!(error.to_string().contains("exit status: 2"), "{error}");
    let stderr = std::fs::read_to_string(fx.root.0.join("preflight.err")).expect("stderr");
    assert!(
        stderr.contains("AKORT_SHIM_BIN") && stderr.contains(&shim.display().to_string()),
        "{stderr}"
    );
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ],
        "never launched"
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert_predecessor_restored(&fx, &before);
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
}

#[tokio::test]
async fn a_traversal_or_daemonless_tar_gz_fails_closed_before_the_swap() {
    let _serial = SERIAL.lock().await;
    for (label, build) in [
        ("traversal", traversal_tar_gz as fn(&Path) -> PathBuf),
        ("no-akortd", |root: &Path| {
            release_tar_gz(root, &sibling_members())
        }),
    ] {
        let update_id = format!("upd-{label}");
        let fx = Fixture::new(label, &update_id);
        let before = seed_predecessor(&fx.db(), &update_id);
        let archive = build(&fx.root.0);
        let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

        let error = run_activation(&fx.with_artifact(archive), &hooks)
            .await
            .expect_err("the archive is refused");
        assert!(
            matches!(error, DaemonError::QuarantineRejected(_)),
            "{label}: {error}"
        );
        assert!(
            !hooks.calls().iter().any(|call| call == "preflight"),
            "{label}: nothing ran"
        );
        assert_eq!(
            std::fs::read(&fx.binary).expect("binary"),
            PREDECESSOR_BINARY,
            "{label}: akortd was never swapped"
        );
        assert!(!fx.prev().exists(), "{label}: no akortd.prev was cut");
        let leftovers: Vec<_> = std::fs::read_dir(fx.binary.parent().expect("bin dir"))
            .expect("bin dir")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name != "akortd")
            .collect();
        assert!(leftovers.is_empty(), "{label}: {leftovers:?}");
        assert_predecessor_restored(&fx, &before);
        assert!(
            read_update_lock_state(&fx.state_dir)
                .expect("lock")
                .is_none()
        );
    }
}
