use super::*;

/// The fixture's root folder, as a launcher installed in its `bin` spells it.
const BESIDE_BIN: &str = "${0%/*}/..";

/// A `.tar.gz` whose only daemon member escapes its directory as `../payload/akortd`.
fn traversal_tar_gz(root: &Path) -> PathBuf {
    let work = root.join("traversal");
    let payload = root.join("payload");
    std::fs::create_dir_all(&work).expect("work dir");
    std::fs::create_dir_all(&payload).expect("payload dir");
    std::fs::write(payload.join("akortd"), candidate_launcher()).expect("payload");
    let archive = root.join("traversal.tar.gz");
    let status = std::process::Command::new("tar")
        .arg("-C")
        .arg(&work)
        .arg("--absolute-names")
        .arg("-czf")
        .arg(&archive)
        .arg("../payload/akortd")
        .status()
        .expect("run tar");
    assert!(status.success(), "tar: {status}");
    let listed = std::process::Command::new("tar")
        .arg("-tzf")
        .arg(&archive)
        .output()
        .expect("list tar");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout).trim(),
        "../payload/akortd",
        "the archive really carries a traversal member"
    );
    archive
}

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
    let launcher = format!("#!/bin/sh\nexec '{AKORTD}' \"$@\" 2>\"{BESIDE_BIN}/preflight.err\"\n");
    let new = Bundle::candidate().with(DAEMON_BINARY_NAME, launcher);
    let fx = Fixture::with_bundles("pre-release", "upd-pre-release", Bundle::predecessor(), new);
    seed_predecessor(&fx.db(), "upd-pre-release");
    record_pre_release_migrations(&fx.db());
    let before = predecessor_rows(&read_only(&fx.db()));
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

    let error = run_activation(&fx.plan, &hooks)
        .await
        .expect_err("the preflight refuses the database");
    assert!(error.to_string().contains("exit status: 1"), "{error}");
    let stderr = std::fs::read_to_string(fx.root.0.join("preflight.err")).expect("stderr");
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
    fx.assert_all_old();
    fx.assert_settled();
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
}

#[tokio::test]
async fn a_real_release_tar_gz_installs_all_five_binaries_and_preflights_its_akortd() {
    let _serial = SERIAL.lock().await;
    let launcher = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >\"{BESIDE_BIN}/preflight.args\"\nexec '{AKORTD}' \"$@\"\n"
    );
    let new = Bundle::candidate().with(DAEMON_BINARY_NAME, launcher);
    let fx = Fixture::with_bundles("f771-targz", "upd-targz", Bundle::predecessor(), new);
    seed_predecessor(&fx.db(), "upd-targz");
    assert_eq!(
        &std::fs::read(&fx.plan.artifact_path).expect("archive")[..2],
        [0x1f, 0x8b],
        "the staged artifact is a gzip archive"
    );
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

    run_activation(&fx.plan, &hooks)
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
    fx.assert_all_new();
    for name in BUNDLE_BINARIES {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(fx.bin_dir().join(name)).expect("meta");
        assert_eq!(meta.permissions().mode() & 0o777, 0o755, "{name}");
    }
    fx.assert_swapping_with_old_saved();
    assert_eq!(schema_of(&fx.db()), LATEST_SCHEMA_VERSION);
    let args = std::fs::read_to_string(fx.root.0.join("preflight.args"))
        .expect("the extracted akortd ran");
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
    assert!(lock.activation_committed);
}

#[tokio::test]
async fn a_candidate_that_cannot_use_its_shim_is_rolled_back_before_the_commit() {
    let _serial = SERIAL.lock().await;
    let shim = std::env::temp_dir().join(format!("akort-no-shim-{}", uuid::Uuid::now_v7()));
    let launcher = format!(
        "#!/bin/sh\nexport AKORT_SHIM_BIN='{}'\nexec '{AKORTD}' \"$@\" 2>\"{BESIDE_BIN}/preflight.err\"\n",
        shim.display()
    );
    let new = Bundle::candidate().with(DAEMON_BINARY_NAME, launcher);
    let fx = Fixture::with_bundles("bad-shim", "upd-shim", Bundle::predecessor(), new);
    let before = seed_predecessor(&fx.db(), "upd-shim");
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

    let error = run_activation(&fx.plan, &hooks)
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
    fx.assert_all_old();
    fx.assert_settled();
    assert_predecessor_restored(&fx, &before);
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
}

fn bare_akortd(root: &Path) -> PathBuf {
    let artifact = root.join("akortd-bare");
    write_executable(&artifact, candidate_launcher().as_bytes());
    artifact
}

#[tokio::test]
async fn a_traversal_or_incomplete_tar_gz_or_a_bare_akortd_is_refused_before_the_drain() {
    let _serial = SERIAL.lock().await;
    for (label, build, reason) in [
        (
            "traversal",
            traversal_tar_gz as fn(&Path) -> PathBuf,
            "is unsafe",
        ),
        (
            "no-akortd",
            |root: &Path| release_tar_gz(root, &Bundle::candidate().without(DAEMON_BINARY_NAME)),
            "has no akortd",
        ),
        ("bare", bare_akortd, "not a release archive"),
    ] {
        let update_id = format!("upd-{label}");
        let fx = Fixture::new(label, &update_id);
        let before = seed_predecessor(&fx.db(), &update_id);
        let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

        let error = run_activation(&fx.with_artifact(build(&fx.root.0)), &hooks)
            .await
            .expect_err("the artifact is refused");
        assert!(
            matches!(&error, DaemonError::QuarantineRejected(why) if why.contains(reason)),
            "{label}: {error}"
        );
        assert_eq!(hooks.calls(), Vec::<String>::new(), "{label}: nothing ran");
        fx.assert_all_old();
        fx.assert_settled();
        assert_predecessor_restored(&fx, &before);
        assert!(
            read_update_lock_state(&fx.state_dir)
                .expect("lock")
                .is_none()
        );
    }
}
