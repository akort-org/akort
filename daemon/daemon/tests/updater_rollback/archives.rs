use std::ffi::OsStr;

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

/// The real akortd; its error output lands in the fixture's `preflight.err`, and what it got, each ended by NUL, in `preflight.args`.
fn logging_candidate() -> Bundle {
    let launcher = format!(
        "#!/bin/sh\nprintf '%s\\0' \"$@\" >\"{BESIDE_BIN}/preflight.args\"\nexec '{AKORTD}' \"$@\" 2>\"{BESIDE_BIN}/preflight.err\"\n"
    );
    Bundle::candidate().with(DAEMON_BINARY_NAME, launcher)
}

#[tokio::test]
async fn a_candidate_that_no_longer_knows_an_argument_is_rolled_back_before_the_commit() {
    let _serial = SERIAL.lock().await;
    let (old, new) = (Bundle::predecessor(), logging_candidate());
    let fx = Fixture::with_bundles("gone-flag", "upd-gone-flag", old, new);
    let before = seed_predecessor(&fx.db(), "upd-gone-flag");
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_start_args(["--seed-atlas", "--a-flag-that-went=/srv/secret-name"]);

    let error = run_activation(&fx.plan, &hooks)
        .await
        .expect_err("the preflight refuses the argument");
    assert!(error.to_string().contains("exit status: 2"), "{error}");
    let stderr = std::fs::read_to_string(fx.root.0.join("preflight.err")).expect("stderr");
    assert!(
        stderr.contains("start argument 2 of 2 (not shown)"),
        "{stderr}"
    );
    let record = updater_state(&fx.db());
    assert_eq!(record["phase"], v1::UpdatePhase::RolledBack as i32);
    for shown in [stderr, error.to_string(), record.to_string()] {
        for hidden in ["secret-name", "a-flag-that-went"] {
            assert!(!shown.contains(hidden), "{shown}");
        }
    }
    assert!(
        !hooks.calls().contains(&"launch".to_owned()),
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

#[tokio::test]
async fn an_update_preflight_acts_on_no_argument() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::with_bundles(
        "all-args",
        "upd-all-args",
        Bundle::predecessor(),
        logging_candidate(),
    );
    let before = seed_predecessor(&fx.db(), "upd-all-args");
    let taken = || std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let (plain, tls) = (taken(), taken());
    let [plain, tls] = [&plain, &tls].map(|held| held.local_addr().expect("address"));
    let ca = fx.root.0.join("ca.pem");
    let cert = rcgen::generate_simple_self_signed(vec!["relay.example".to_owned()]).expect("cert");
    std::fs::write(&ca, cert.cert.pem()).expect("ca");
    let (absent, ca) = (fx.root.0.join("absent"), ca.display());
    let gone = absent.display();
    let key = URL_SAFE_NO_PAD.encode([4u8; 32]);
    // The update's own state folder and id come after these and count.
    let start = format!(
        "--state-dir {gone} {PREFLIGHT_UPDATE_ID_ARG} upd-other --listen {plain} --listen-tls {tls} \
         --environment-id {ENV} --environment-name a_b --allow-uncontained-local-workers \
         --workspace ws={gone} --mcp-bridge {gone} --mcp-bridge-arg --state-dir \
         --adapter-bin claude={gone} --route-endpoint acct=https://gpu.example/v1;secret=file:{gone} \
         --forge-token github=file:{gone} --cgroup-delegated {gone} --egress-trusted 192.0.2.1:443 \
         --coord-url https://relay.example --coord-ca {ca} --coord-operator-pub {key} \
         --coord-generic-wake --update-check-interval-secs 60 --tray --desktop-bin {gone} \
         --desktop-managed"
    );
    let start: Vec<&str> = start
        .split(' ')
        .map(|arg| if arg == "a_b" { "a b" } else { arg })
        .collect();
    let (_, usage) = refusal(&[OsStr::new("--help")]).await;
    let words = usage.split(|c: char| !c.is_ascii_alphanumeric() && c != '-');
    let flags: BTreeSet<&str> = words.filter(|word| word.starts_with("--")).collect();
    assert!(flags.len() > 20, "{usage}");
    let left_out = "--seed-atlas --update-preflight --allow-insecure-plaintext-remote";
    for flag in flags {
        assert!(start.contains(&flag) || left_out.contains(flag), "{flag}");
    }

    let (db, compared) = (fx.db(), Arc::new(AtomicUsize::new(0)));
    let seen = compared.clone();
    // The commit that follows adds a row of its own.
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_start_args(start.clone())
        .with_probe(ActivationFaultPoint::AfterPreflight, move || {
            assert_eq!(predecessor_rows(&read_only(&db)), before);
            seen.fetch_add(1, Ordering::SeqCst);
        });
    let outcome = run_activation(&fx.plan, &hooks).await;
    let stderr = std::fs::read_to_string(fx.root.0.join("preflight.err")).expect("stderr");
    outcome.unwrap_or_else(|error| panic!("{error}: {stderr}"));
    assert!(!absent.exists(), "nothing named is created");
    assert_eq!(compared.load(Ordering::SeqCst), 1, "the rows were compared");
    let got = std::fs::read_to_string(fx.root.0.join("preflight.args")).expect("arguments");
    let got: Vec<&str> = got.split_terminator('\0').collect();
    assert_eq!(got[1..got.len() - 4], start, "the candidate got them all");
}

/// [`refused_by`] the akortd that was built.
async fn refusal(args: &[&OsStr]) -> (Option<i32>, String) {
    refused_by(AKORTD.as_ref(), args).await
}

/// The exit code and whole error output of this akortd, its stdin held open until it exits.
pub(super) async fn refused_by(akortd: &Path, args: &[&OsStr]) -> (Option<i32>, String) {
    let mut child = tokio::process::Command::new(akortd)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("run akortd");
    let supervisor_pipe = child.stdin.take();
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("akortd ends in time")
        .expect("wait");
    drop(supervisor_pipe);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stderr)
}

#[tokio::test]
async fn an_update_preflight_gives_the_place_of_a_refused_argument_and_never_its_value() {
    use std::os::unix::ffi::OsStrExt;
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("refused", "upd-refused");
    seed_predecessor(&fx.db(), "upd-refused");
    let mut guard = acquire_update_lock(&fx.state_dir, lock_state(&fx, "upd-refused", false))
        .expect("update lock");
    guard
        .update(|state| state.phase = UpdateLockPhase::Preflight)
        .expect("phase");
    let unplaced = "refuses its start arguments or its environment (not shown)";
    // A last flag without its value takes the update's own `--state-dir` for it.
    let last = "akortd: this version refuses start argument 2 of 2 (not shown)\n";
    let cases: [(&[u8], &str); 18] = [
        (b"--tray|--gone=hunter2", "argument 2 of 2"),
        (b"hunter2|--tray", "argument 1 of 2"),
        (b"--tray|hunter2 --hunter2 x", "argument 2 of 2"),
        (b"a=--hunter2", "argument 1 of 1"),
        (b"--tray|--hunter2|--tray", "argument 2 of 3"),
        (b"--gone:hunter2", "argument 1 of 1"),
        (b"\"hunter2\": --hunter2\nhunter2", "argument 1 of 1"),
        (b"--workspace|hunter2|--tray", "argument 2 of 3"),
        (b"--environment-name|--hunter2|--gone", "argument 3 of 3"),
        (
            b"--environment-name|--preflight-update-id|--gone=hunter2",
            "argument 3 of 3",
        ),
        (b"--tray|--listen", last),
        (b"--tray|--environment-name", last),
        (b"--workspace|hunter2\xff", "argument 2 of 2"),
        (b"--coord-url|http://hunter2.example", unplaced),
        (b"--desktop-bin|/hunter2", unplaced),
        (
            b"--coord-url|https://r.example|--coord-ca|/hunter2",
            unplaced,
        ),
        (b"--listen|192.0.2.77:1", unplaced),
        (b"--environment-id|hunter2", "does not fit the database"),
    ];
    for (start, said) in cases {
        let mut args = vec![OsStr::new("--update-preflight")];
        args.extend(start.split(|byte| *byte == b'|').map(OsStr::from_bytes));
        args.extend([OsStr::new("--state-dir"), fx.state_dir.as_os_str()]);
        args.extend([PREFLIGHT_UPDATE_ID_ARG, "upd-refused"].map(OsStr::new));
        let (code, stderr) = refusal(&args).await;
        let expected = if said.contains("database") { 1 } else { 2 };
        assert_eq!(code, Some(expected), "{args:?}: {stderr}");
        assert!(stderr.contains(said), "{args:?}: {stderr}");
        for hidden in ["hunter2", "192.0.2.77", ENV, "--"] {
            assert!(!stderr.contains(hidden), "{args:?}: {stderr}");
        }
    }
    guard.clear().expect("clear");
    println!("variants: {}", cases.len());

    // The word as a value doesn't make a start or a trial by hand the trial of an update.
    for front in ["--tray", "--update-preflight"] {
        let args = [
            front,
            "--environment-name",
            PREFLIGHT_UPDATE_ID_ARG,
            "--gone=value",
        ];
        let (code, stderr) = refusal(&args.map(OsStr::new)).await;
        assert_eq!(code, Some(2), "{stderr}");
        let said = "unknown argument \"--gone=value\"";
        assert!(stderr.starts_with(said), "{front}: {stderr}");
        let (code, stderr) = refusal(&[OsStr::new(front), OsStr::from_bytes(b"hunter2\xff")]).await;
        assert_eq!(code, Some(2), "no panic: {stderr}");
        let said = "start argument 2 of 2 is not valid UTF-8 (not shown)";
        assert!(
            stderr.contains(said) && !stderr.contains("hunter2"),
            "{stderr}"
        );
    }
    let (code, stderr) = refusal(&[OsStr::from_bytes(b"hunter2\xff")]).await;
    assert_eq!(code, Some(2), "no panic: {stderr}");
    assert!(!stderr.contains("hunter2"), "{stderr}");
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
