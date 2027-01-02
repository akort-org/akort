use super::bindings::BindingRecord;
#[cfg(target_os = "linux")]
use super::test_support::{
    StandInHost, accept_ws, server_frame, short_root, write_binding_record, write_host_record,
};
use super::tests::*;
use super::*;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn codex_launcher_start_passes_the_validated_codex_home_to_the_child() {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akcx-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(&root).unwrap();
    let dir = akort_daemon_kernel::test_support::TempDir(root);
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    let home = register_local_codex(&state_dir, &user, "acct").await;
    let log = dir.0.join("child.log");
    let script = dir.0.join("fake-codex.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"CODEX_HOME=${CODEX_HOME:-}\" > \"$FAKE_LOG\"\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let launcher = CodexLauncher::new(
        CodexConfig {
            binary: script,
            state_dir: state_dir.join("codex"),
            env: [
                ("HOME".into(), user.display().to_string()),
                ("FAKE_LOG".into(), log.display().to_string()),
            ]
            .into(),
            startup_timeout: Duration::from_secs(2),
            containment: uncontained(),
            ..CodexConfig::default()
        },
        Arc::new(ProcfsHost),
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let slot = host_slot("acct", "a1");
    let env = BTreeMap::from([("HOME".to_owned(), user.display().to_string())]);
    let validated = launcher
        .resolve_and_verify_account_home("acct", &slot, Some(&env), None)
        .unwrap()
        .expect("resolved account home");
    assert_eq!(validated, home);
    let context = launcher
        .host_context(&key, &worktree_spec(&dir.0, env))
        .unwrap();
    launcher.contexts.lock().insert(slot.clone(), context);
    let started = launcher.start(&slot, "inst-1").await;
    assert!(started.is_err(), "{:?}", started.map(|_| ()));
    let logged = std::fs::read_to_string(&log).unwrap();
    assert_eq!(logged.trim(), format!("CODEX_HOME={}", validated.display()));
    assert!(
        state_dir.join("codex/inst-1").join(HOST_FILE).exists(),
        "the host's records live in the daemon-private state dir"
    );
    let socket_dir = agent_instance(&state_dir, "a1", "inst-1");
    assert!(
        socket_dir.is_dir(),
        "the socket dir lives in its agent's home"
    );
    for private in [HOST_FILE, BINDINGS_DIR, LOG_FILE] {
        assert!(
            !socket_dir.join(private).exists(),
            "{private} is never in the sandbox-writable socket dir"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_host_record_missing_any_required_field_is_refused() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let (app, _config) = codex_fixture(&dir, []);
    let launcher = app.supervisor.launcher();
    let (dirs, uri) = contained_instance(launcher, "a1", "inst");
    let home = fallback_home(launcher, &dirs);
    write_host_record(&dirs, std::process::id(), &home, "a1");
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    assert!(launcher.verify_reattach_dir(&dirs, Some(&key)).is_ok());
    let binding = SessionBinding {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: "tok".into(),
        control_channel_uri: Some(uri.clone()),
    };
    let path = dirs.meta.join(HOST_FILE);
    let whole: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for field in [
        "socket",
        "pid",
        "start_identity",
        "account_key",
        "codex_home",
        "agent_id",
        "contained",
        "worktree",
        "launch",
    ] {
        let mut partial = whole.clone();
        assert!(partial.as_object_mut().unwrap().remove(field).is_some());
        std::fs::write(&path, partial.to_string()).unwrap();
        let refused = launcher.connect(&uri).await;
        assert!(
            matches!(&refused, Err(PoolError::Unverified(reason)) if reason.contains(field)),
            "{field}: {:?}",
            refused.err()
        );
        assert_eq!(
            app.reattach(&key, &binding).await,
            Err(ReattachRefused::Mismatch),
            "{field}"
        );
    }
}

#[test]
fn a_binding_record_missing_any_key_is_refused() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-binding");
    let records = dir.0.join("host").join(BINDINGS_DIR);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&records)
        .unwrap();
    let path = records.join("tok.json");
    let read = || Bindings(&dir.0.join("host")).read("tok");
    let whole = serde_json::to_value(BindingRecord {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: "tok".into(),
        control_channel_uri: None,
        thread_id: None,
        effort: None,
        unbound: false,
    })
    .unwrap();
    std::fs::write(&path, whole.to_string()).unwrap();
    assert!(read().unwrap().is_some());
    for field in whole.as_object().unwrap().keys() {
        let mut partial = whole.clone();
        partial.as_object_mut().unwrap().remove(field).unwrap();
        std::fs::write(&path, partial.to_string()).unwrap();
        let refused = read();
        assert!(
            matches!(&refused, Err(PoolError::Launch(reason)) if reason.contains(field)),
            "{field}: {refused:?}"
        );
    }
}

#[tokio::test]
async fn a_host_whose_worktree_does_not_resolve_is_never_started() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-no-worktree");
    let (app, _config) = codex_fixture(&dir, []);
    let launcher = app.supervisor.launcher();
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let missing = dir.0.join("gone");
    let context = launcher
        .host_context(&key, &worktree_spec(&missing, BTreeMap::new()))
        .unwrap();
    std::fs::remove_dir_all(&missing).unwrap();
    let slot = host_slot("acct", "a1");
    launcher.contexts.lock().insert(slot.clone(), context);
    let refused = launcher.start(&slot, "inst").await.map(|_| ());
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("codex: worktree")),
        "{refused:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn reattach_refuses_host_record_pointing_to_live_codex_home() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    let live = user.join(".codex");
    std::fs::create_dir_all(&live).unwrap();
    let state_dir = dir.0.join("state");
    let _home = register_local_codex(&state_dir, &user, "acct").await;
    let (app, _config) = codex_fixture(&dir, [("HOME", user.display().to_string())]);
    let (dirs, uri) = contained_instance(app.supervisor.launcher(), "a1", "inst");
    write_host_record(&dirs, std::process::id(), &live, "a1");
    let refused = app.supervisor.launcher().connect(&uri).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(_))),
        "{:?}",
        refused.err()
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let binding = SessionBinding {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: "tok".into(),
        control_channel_uri: Some(uri),
    };
    assert_eq!(
        app.reattach(&key, &binding).await,
        Err(ReattachRefused::Mismatch)
    );
}

#[tokio::test]
async fn relative_codex_home_is_refused() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::create_dir_all(dir.0.join("state")).unwrap();
    let launcher = CodexLauncher::new(
        CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: dir.0.join("state/codex"),
            env: [("HOME".into(), user.display().to_string())].into(),
            ..CodexConfig::default()
        },
        Arc::new(ProcfsHost),
    );
    let refused = launcher.resolve_and_verify_account_home(
        "acct",
        "acct",
        Some(&BTreeMap::from([
            ("HOME".into(), user.display().to_string()),
            (ENV_CODEX_HOME.into(), "relative/codex".to_string()),
        ])),
        None,
    );
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("must be an absolute path")),
        "{refused:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_fallback_home_pinned_before_registration_is_refused_once_registered() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    let app = CodexAppServer::new(
        Arc::new(ProcfsHost),
        CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: state_dir.join("codex"),
            env: [("HOME".into(), user.display().to_string())].into(),
            ..CodexConfig::default()
        },
    );
    let launcher = app.supervisor.launcher();
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let slot = host_slot("acct", "a1");
    std::fs::create_dir_all(&state_dir).unwrap();
    let (instance, uri) = contained_instance(launcher, "a1", "inst-1");
    let fallback = launcher
        .resolve_and_verify_account_home("acct", &slot, None, Some(instance.address.socket_dir()))
        .unwrap()
        .expect("fallback home");
    assert_eq!(
        fallback,
        agent_instance(&state_dir, "a1", "inst-1.home"),
        "the fallback home sits beside the socket dir, never inside it"
    );
    std::fs::create_dir_all(&fallback).unwrap();
    write_host_record(&instance, std::process::id(), &fallback, "a1");
    assert!(launcher.verify_reattach_dir(&instance, Some(&key)).is_ok());
    let other = akort_daemon_kernel::test_support::key("a2", "codex", "acct");
    assert!(
        matches!(
            launcher.verify_reattach_dir(&instance, Some(&other)),
            Err(PoolError::LaunchRefused(msg)) if msg.contains("different agent")
        ),
        "another agent's host is never reattached"
    );

    register_local_codex(&state_dir, &user, "acct").await;
    let spec = LaunchSpec {
        env: [("HOME".into(), user.display().to_string())].into(),
        ..LaunchSpec::default()
    };
    let stale = |result: &Result<_, PoolError>| matches!(result, Err(PoolError::LaunchRefused(msg)) if msg.contains("not the registered Local home"));
    let resolved = launcher.resolve_and_verify_account_home("acct", &slot, Some(&spec.env), None);
    assert!(stale(&resolved), "{resolved:?}");
    let prepared = app.prepare(&key, &spec).await;
    assert!(
        matches!(&prepared, Err(PoolError::LaunchRefused(msg)) if msg.contains("not the registered Local home")),
        "{:?}",
        prepared.err()
    );
    let binding = SessionBinding {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: "tok".into(),
        control_channel_uri: Some(uri.clone()),
    };
    let opened = app.spawn(&key, &spec, &binding).await;
    assert!(
        matches!(&opened, Err(PoolError::LaunchRefused(msg)) if msg.contains("not the registered Local home")),
        "{:?}",
        opened.err()
    );
    assert!(launcher.verify_reattach_dir(&instance, Some(&key)).is_err());
    assert_eq!(
        app.reattach(&key, &binding).await,
        Err(ReattachRefused::Mismatch),
        "the still-live fallback host is never reattached"
    );

    let conn =
        rusqlite::Connection::open(state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE))
            .unwrap();
    akort_daemon_routing::routing::accounts::disable(&conn, "acct", 2).unwrap();
    let disabled = launcher.resolve_and_verify_account_home("acct", &slot, Some(&spec.env), None);
    assert!(
        matches!(&disabled, Err(PoolError::LaunchRefused(msg)) if msg.contains("disabled")),
        "{disabled:?}"
    );
}

/// An unknown liveness is no exit: the host is reported with its identity and its pin refuses a second one.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_host_whose_exit_is_unproven_is_reported_as_still_running() {
    let dir = short_root();
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let script = dir.0.join("fake-codex.sh");
    let asked = dir.0.join("asked");
    let body = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && touch {}\nexit 0\n",
        asked.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = BTreeMap::from([("HOME".to_owned(), user.display().to_string())]);
    let app = CodexAppServer::new(
        Arc::new(FixedHost(Liveness::Unknown)),
        CodexConfig {
            binary: script,
            state_dir: state_dir.join("codex"),
            env: env.clone(),
            startup_timeout: Duration::from_secs(2),
            containment: uncontained(),
            ..CodexConfig::default()
        },
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let spec = worktree_spec(&dir.0, env);
    let first = app.prepare(&key, &spec).await;
    assert!(
        matches!(&first, Err(PoolError::MayStillRun(Some(_)))),
        "{first:?}"
    );
    assert!(
        !asked.exists(),
        "no version is asked before the end is proven"
    );
    let second = app.prepare(&key, &spec).await;
    assert!(
        matches!(&second, Err(PoolError::Launch(reason)) if reason.contains("live-pinned")),
        "{second:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn same_adapter_launches_on_registered_home_after_old_fallback_host_exits() {
    let dir = short_root();
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    let log = dir.0.join("child.log");
    let script = dir.0.join("fake-codex.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"CODEX_HOME=${CODEX_HOME:-}\" > \"$FAKE_LOG\"\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let app = CodexAppServer::new(
        Arc::new(ProcfsHost),
        CodexConfig {
            binary: script,
            state_dir: state_dir.join("codex"),
            env: [
                ("HOME".into(), user.display().to_string()),
                ("FAKE_LOG".into(), log.display().to_string()),
            ]
            .into(),
            startup_timeout: Duration::from_secs(2),
            containment: uncontained(),
            ..CodexConfig::default()
        },
    );
    let launcher = app.supervisor.launcher();
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let slot = host_slot("acct", "a1");
    std::fs::create_dir_all(&state_dir).unwrap();
    let (instance, _) = contained_instance(launcher, "a1", "old");
    let fallback = launcher
        .resolve_and_verify_account_home("acct", &slot, None, Some(instance.address.socket_dir()))
        .unwrap()
        .expect("fallback home");
    std::fs::create_dir_all(&fallback).unwrap();
    let mut old = StandInHost::spawn();
    write_host_record(&instance, old.pid(), &fallback, "a1");
    assert!(launcher.verify_reattach_dir(&instance, Some(&key)).is_ok());

    let home = register_local_codex(&state_dir, &user, "acct").await;
    let plain = BTreeMap::from([("HOME".to_owned(), user.display().to_string())]);
    let mut explicit = plain.clone();
    explicit.insert(ENV_CODEX_HOME.into(), home.display().to_string());
    for (env, reason) in [
        (&plain, "not the registered Local home"),
        (&explicit, "already bound to a different CODEX_HOME"),
    ] {
        let refused = launcher.resolve_and_verify_account_home("acct", &slot, Some(env), None);
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains(reason)),
            "{refused:?}"
        );
        let spec = LaunchSpec {
            env: env.clone(),
            ..LaunchSpec::default()
        };
        let prepared = app.prepare(&key, &spec).await;
        assert!(
            matches!(&prepared, Err(PoolError::LaunchRefused(msg)) if msg.contains(reason)),
            "{prepared:?}"
        );
    }
    assert!(
        !log.exists(),
        "no host starts while the fallback host lives"
    );

    old.0.kill().unwrap();
    old.reap();
    for env in [&plain, &explicit] {
        assert_eq!(
            launcher
                .resolve_and_verify_account_home("acct", &slot, Some(env), None)
                .unwrap(),
            Some(home.clone())
        );
    }
    let spec = worktree_spec(&dir.0, plain);
    let started = app.prepare(&key, &spec).await;
    assert!(
        matches!(&started, Err(PoolError::NeverRan(_))),
        "the fake host exits before listening: {started:?}"
    );
    let logged = std::fs::read_to_string(&log).unwrap();
    assert_eq!(logged.trim(), format!("CODEX_HOME={}", home.display()));
    assert!(
        launcher.account_homes.lock().get(&slot).is_none(),
        "a host that never became ready leaves no pin"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unverified_host_binding_reads_absent_only_once_its_host_exited() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let (app, _config) = codex_fixture(&dir, []);
    let mut host = StandInHost::spawn();
    let (_, uri) = moved_home_host(&app, host.pid());
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let binding = SessionBinding {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: "tok".into(),
        control_channel_uri: Some(uri.clone()),
    };
    assert_eq!(
        app.reattach(&key, &binding).await,
        Err(ReattachRefused::Mismatch)
    );
    let other = akort_daemon_kernel::test_support::key("a1", "codex", "other");
    host.0.kill().unwrap();
    host.reap();
    assert_eq!(
        app.reattach(&other, &binding).await,
        Err(ReattachRefused::Mismatch),
        "another account's binding is never proven gone by this host"
    );
    assert_eq!(
        app.reattach(&key, &binding).await,
        Err(ReattachRefused::Absent)
    );
    assert!(
        app.supervisor.launcher().connect(&uri).await.is_err(),
        "the unverified host is never published"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn open_bindings_are_read_from_the_records_and_a_lost_or_bad_one_is_an_error() {
    let dir = short_root();
    let (app, _config) = codex_fixture(&dir, []);
    let launcher = app.supervisor.launcher();
    let (dirs, uri) = contained_instance(launcher, "a1", "inst");
    let home = fallback_home(launcher, &dirs);
    write_host_record(&dirs, std::process::id(), &home, "a1");
    let listener = tokio::net::UnixListener::bind(&dirs.address.socket).unwrap();
    let connected = async { tokio::join!(launcher.connect(&uri), accept_ws(&listener)) };
    let (host, _peer) = tokio::time::timeout(Duration::from_secs(10), connected)
        .await
        .expect("the host answered the handshake");
    let host = host.unwrap();
    assert_eq!(launcher.open_bindings(&host).await, Ok(Vec::new()));

    let binding = |token: &str| SessionBinding {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: token.into(),
        control_channel_uri: Some(uri.clone()),
    };
    let (gone, open) = (binding("bind:1"), binding("bind:2"));
    launcher.write_binding(&host, &gone).await.unwrap();
    write_binding_record(&dirs.meta, &open, "thr-2");
    host.bindings().unbind(&gone, None).unwrap();
    let records = dirs.meta.join(BINDINGS_DIR);
    std::fs::write(records.join(".bind_3.json.tmp.1"), "{").unwrap();
    assert_eq!(launcher.open_bindings(&host).await, Ok(vec![open.clone()]));

    let path = records.join(binding_file("bind:2"));
    let good = std::fs::read(&path).unwrap();
    for bad in ["", "{}", "["] {
        std::fs::write(&path, bad).unwrap();
        let read = launcher.open_bindings(&host).await;
        assert!(matches!(read, Err(PoolError::Launch(_))), "{bad}: {read:?}");
    }
    std::fs::write(&path, &good).unwrap();
    let copy = records.join("other.json");
    std::fs::copy(&path, &copy).unwrap();
    let misnamed = launcher.open_bindings(&host).await;
    assert!(
        matches!(misnamed, Err(PoolError::Unverified(_))),
        "{misnamed:?}"
    );
    std::fs::remove_file(&copy).unwrap();
    let long = [good, vec![b' '; 2 << 20]].concat();
    std::fs::write(&path, long).unwrap();
    assert_eq!(
        launcher.open_bindings(&host).await,
        Ok(vec![open.clone()]),
        "no size makes a record unreadable"
    );

    let outside = dir.0.join("outside");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&outside)
        .unwrap();
    std::fs::rename(&path, outside.join("record")).unwrap();
    std::os::unix::fs::symlink(outside.join("record"), &path).unwrap();
    assert!(
        launcher.open_bindings(&host).await.is_err(),
        "a linked record"
    );
    std::fs::remove_file(outside.join("record")).unwrap();
    std::fs::remove_dir_all(&records).unwrap();
    std::os::unix::fs::symlink(&outside, &records).unwrap();
    let linked = launcher.open_bindings(&host).await;
    assert!(linked.is_err(), "a link to an empty folder: {linked:?}");
    assert!(launcher.write_binding(&host, &open).await.is_err());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    std::fs::remove_file(&records).unwrap();
    assert!(launcher.open_bindings(&host).await.is_err());
    assert!(launcher.write_binding(&host, &open).await.is_err());
    assert!(!records.exists(), "a lost folder is not recreated");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_detached_terminate_unbinds_the_exact_binding_on_an_unverified_host() {
    let dir = short_root();
    let (app, _config) = codex_fixture(&dir, []);
    let (dirs, uri) = moved_home_host(&app, std::process::id());
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let binding = SessionBinding {
        resume_attempt_id: "resume".into(),
        session_gen: 1,
        session_bind_token: "tok".into(),
        control_channel_uri: Some(uri.clone()),
    };
    write_binding_record(&dirs.meta, &binding, "thr-1");
    let launch = |external: &str| SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: external.into(),
        control_channel_uri: Some(uri.clone()),
        session_bind_token: "tok".into(),
        process_group_token: None,
    };
    let listener = tokio::net::UnixListener::bind(&dirs.address.socket).unwrap();
    let peer = tokio::spawn(async move {
        for loaded in ["thr-other", "thr-1"] {
            let (mut reader, mut write) = accept_ws(&listener).await;
            let ws::Message::Text(request) = ws::read_message(&mut reader, MAX_FRAME_BYTES)
                .await
                .unwrap()
            else {
                panic!("thread/loaded/list expected");
            };
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "thread/loaded/list");
            let answer = json!({ "id": request["id"], "result": { "data": [loaded] } });
            write
                .write_all(&server_frame(&answer.to_string()))
                .await
                .unwrap();
        }
    });

    let stored = || {
        Bindings(&dirs.meta)
            .read(&binding.session_bind_token)
            .unwrap()
            .expect("binding record")
    };
    let wrong = app.terminate(&launch("thr-other")).await;
    assert!(
        matches!(&wrong, Err(PoolError::BindingMismatch(_))),
        "{wrong:?}"
    );
    assert_eq!(
        app.reattach(&key, &binding).await,
        Err(ReattachRefused::Mismatch)
    );
    let elsewhere = app.terminate(&launch("thr-1")).await;
    assert!(
        matches!(&elsewhere, Err(PoolError::BindingMismatch(_))),
        "a live host that holds another thread proves nothing: {elsewhere:?}"
    );
    assert!(!stored().unbound, "a refused teardown keeps the binding");
    assert_eq!(
        app.terminate(&launch("thr-1")).await,
        Ok(TerminateOutcome::Unbound)
    );
    assert!(
        app.sessions.lock().is_empty(),
        "the unverified host is never published"
    );
    tokio::time::timeout(Duration::from_secs(10), peer)
        .await
        .expect("the fake host answered both lookups")
        .unwrap();
    let unbound = stored();
    assert!(unbound.unbound);
    assert_eq!(unbound.binding(), binding);
    assert_eq!(unbound.thread_id.as_deref(), Some("thr-1"));
    assert_eq!(
        app.terminate(&launch("thr-1")).await,
        Ok(TerminateOutcome::Unbound),
        "a repeated teardown reads the durable unbind without connecting"
    );
    assert_eq!(
        app.reattach(&key, &binding).await,
        Err(ReattachRefused::Absent)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn contained_host_is_supervised_by_shim() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::OnceLock;

    let policy = ContainmentPolicy::new();
    if let Err(reason) = akort_daemon_containment::containment::probe_containment_available(&policy)
    {
        akort_daemon_kernel::test_support::without_rig(format!(
            "bubblewrap sandbox unavailable: {reason}"
        ));
        return;
    }
    static SHIM: OnceLock<PathBuf> = OnceLock::new();
    let shim_binary = SHIM
        .get_or_init(|| {
            if let Some(path) = std::env::var_os(akort_shim::ENV_SHIM_BIN) {
                let path = PathBuf::from(path);
                assert!(path.is_file(), "AKORT_SHIM_BIN {path:?} is not a file");
                return std::fs::canonicalize(&path).unwrap_or(path);
            }
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let output = std::process::Command::new(cargo)
                .args(["build", "-p", "akort-shim", "--message-format=json"])
                .stderr(Stdio::inherit())
                .output()
                .expect("run cargo build for akort-shim");
            assert!(output.status.success(), "cargo build -p akort-shim failed");
            let built = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|msg| msg["reason"] == "compiler-artifact")
                .filter(|msg| msg["target"]["name"] == "akort-shim")
                .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
                .next_back()
                .expect("cargo reported no akort-shim executable");
            std::fs::canonicalize(&built).unwrap_or(built)
        })
        .clone();

    let dir = short_root();
    let state_dir = dir.0.join("s");
    let worktree = dir.0.join("w");
    let bin = dir.0.join("bin");
    for path in [&state_dir, &worktree, &bin] {
        std::fs::create_dir_all(path).unwrap();
    }
    let mock_codex = bin.join("codex");
    std::fs::write(
        &mock_codex,
        include_str!(
            "../../../daemon/daemon/tests/provider_adapters_e2e/fixtures/codex/mock-app-server.py"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mock_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

    let launcher = CodexLauncher::new(
        CodexConfig {
            binary: mock_codex,
            state_dir: state_dir.join("codex"),
            daemon_state_dir: Some(state_dir.clone()),
            containment: policy.with_extra_ro_path(&bin),
            shim_binary: Some(shim_binary),
            ..CodexConfig::default()
        },
        Arc::new(ProcfsHost),
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let slot = host_slot("acct", "a1");
    let context = launcher
        .host_context(&key, &worktree_spec(&worktree, BTreeMap::new()))
        .unwrap();
    launcher.contexts.lock().insert(slot.clone(), context);
    let started = launcher
        .start(&slot, "inst-shim")
        .await
        .expect("contained codex host starts under akort-shim");
    let record = CodexLauncher::record_of(&started.handle.dirs.meta).expect("host record");
    assert!(record.contained);
    let host_pid = record.pid;
    let cmdline = std::fs::read(format!("/proc/{host_pid}/cmdline")).expect("host cmdline");
    let first_arg = cmdline
        .split(|&b| b == 0)
        .next()
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .unwrap_or_default();
    assert!(
        Path::new(&first_arg)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with(akort_shim::BINARY_NAME)),
        "expected akort-shim host pid {host_pid}, got cmdline {first_arg:?}"
    );

    let bwrap_child = std::fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find(|&pid| {
            let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
                return false;
            };
            let ppid = status
                .lines()
                .find_map(|line| line.strip_prefix("PPid:"))
                .and_then(|rest| rest.trim().parse::<u32>().ok());
            if ppid != Some(host_pid) {
                return false;
            }
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            comm.trim() == "bwrap"
        });
    assert!(
        bwrap_child.is_some(),
        "expected a bwrap child whose PPid equals akort-shim pid {host_pid}"
    );

    launcher
        .stop(&started.handle)
        .await
        .expect("stop shim-supervised codex host");
    let sockets = akort_shim::client::ShimClient::list(&state_dir.join(akort_shim::SHIMS_DIR))
        .expect("list shim sockets");
    assert!(
        sockets.is_empty(),
        "shim socket should be cleaned up: {sockets:?}"
    );
}

#[test]
fn thread_config_disables_multi_agent_and_read_only_freeform_patch() {
    let base_mcp = json!({
        "mcp_servers.akort.command": "/opt/akort-mcp-bridge",
        "mcp_servers.akort.args": ["stdio", "/tmp/mcp.sock"],
        "mcp_servers.akort.env": { ENV_AGENT_TOKEN: "tok" },
    });
    let coding = thread_config(Some(base_mcp.clone()), Some(CanonicalRole::Implementer));
    assert_eq!(coding["mcp_servers.akort.command"], "/opt/akort-mcp-bridge");
    assert_eq!(coding["features.multi_agent"], false);
    assert!(coding.get("features.apply_patch_freeform").is_none());

    let bare = thread_config(None, None);
    assert_eq!(bare, json!({ "features.multi_agent": false }));

    for role in [
        CanonicalRole::Researcher,
        CanonicalRole::Reviewer,
        CanonicalRole::SpecReviewer,
        CanonicalRole::Watcher,
    ] {
        let ro = thread_config(Some(base_mcp.clone()), Some(role));
        assert_eq!(ro["features.multi_agent"], false, "{role:?}");
        assert_eq!(ro["features.apply_patch_freeform"], false, "{role:?}");
        assert_eq!(ro["mcp_servers.akort.command"], "/opt/akort-mcp-bridge");
    }
}

#[test]
fn sandbox_grants_ro_state_file_for_folders_manifest() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-manifest");
    let state_dir = dir.0.join("state");
    let worktree = dir.0.join("wt");
    let socket_dir = dir.0.join("sock");
    let codex_home = dir.0.join("codex-home");
    for p in [&state_dir, &worktree, &socket_dir, &codex_home] {
        std::fs::create_dir_all(p).unwrap();
    }
    let manifest = state_dir.join("launch_context/folders-a1.json");
    let launcher = CodexLauncher::new(
        CodexConfig {
            state_dir: state_dir.join("codex"),
            ..CodexConfig::default()
        },
        Arc::new(ProcfsHost),
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let env = BTreeMap::from([(
        ENV_FOLDERS_MANIFEST.to_owned(),
        manifest.to_string_lossy().into_owned(),
    )]);
    let ctx = launcher
        .host_context(&key, &worktree_spec(&worktree, env))
        .unwrap();
    let sandbox = launcher
        .sandbox(&ctx, &state_dir, &socket_dir, &codex_home)
        .unwrap();
    assert_eq!(sandbox.ro_state_files, vec![manifest.clone()]);
    assert_eq!(
        sandbox
            .extra_env
            .get(ENV_FOLDERS_MANIFEST)
            .map(String::as_str),
        Some(manifest.to_string_lossy().as_ref())
    );
}
