use super::*;
use crate::file_lock::HeldFileLock;

#[test]
fn plaintext_listeners_stay_on_loopback_unless_explicitly_allowed() {
    let addr = |raw: &str| raw.parse::<std::net::SocketAddr>().unwrap();
    assert!(validate_plaintext_listener(addr("127.0.0.1:1"), false).is_ok());
    assert!(validate_plaintext_listener(addr("[::ffff:127.0.0.1]:1"), false).is_ok());
    assert!(matches!(
        validate_plaintext_listener(addr("0.0.0.0:1"), false),
        Err(DaemonError::InsecureListener(_))
    ));
    assert!(validate_plaintext_listener(addr("0.0.0.0:1"), true).is_ok());
}

#[test]
fn a_held_update_lock_keeps_every_other_open_out() {
    let dir = TempDir::new("update-lock");
    let file = akort_daemon_kernel::ipc::open_private_lock_file(
        &dir.0,
        akort_daemon_updater::updater::activate::UPDATE_LOCK_GUARD_FILE,
    )
    .unwrap();
    let lock = HeldFileLock::try_exclusive(file)
        .unwrap()
        .expect("the update lock is free");
    let refused = AkortDaemon::open(DaemonConfig::new(&dir.0));
    assert!(
        refused.as_ref().is_err_and(|error| error
            .to_string()
            .contains("update activation is in progress")),
        "{:?}",
        refused.err()
    );
    assert!(
        !dir.0.join(storage::DATABASE_FILE).exists(),
        "nothing opened"
    );
    drop(lock);
    AkortDaemon::open(DaemonConfig::new(&dir.0))
        .expect("a released lock opens normally")
        .shutdown();
}

#[test]
fn a_refused_database_gets_no_owner_record_keys_or_token() {
    let dir = TempDir::new("refused-database");
    let database = dir.0.join(storage::DATABASE_FILE);
    let old = rusqlite::Connection::open(&database).expect("create");
    old.execute_batch(
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied_at TEXT NOT NULL);
         INSERT INTO schema_migrations VALUES (1, 'c1082fecc47670fc', 'then');",
    )
    .expect("a pre-release database");
    old.close().expect("close");
    let before = std::fs::read(&database).expect("read");
    let refused = AkortDaemon::open(DaemonConfig::new(&dir.0));
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("pre-release")),
        "{:?}",
        refused.err()
    );
    assert_eq!(std::fs::read(&database).expect("read"), before);
    let host_keys = std::path::Path::new(crate::mesh::host_keys::HOST_KEYS_DIR)
        .join(crate::mesh::host_keys::HOST_KEYS_FILE);
    assert!(!dir.0.join(host_keys).exists(), "no host key");
    assert!(!dir.0.join(SESSION_TOKEN_FILE).exists(), "no session token");
    let owners = std::fs::read(dir.0.join(LOCK_FILE)).expect("lock file");
    assert!(owners.is_empty(), "no owner record");
}

#[cfg(unix)]
#[tokio::test]
async fn reopen_waits_out_a_child_still_holding_the_released_lock_fd() {
    let dir = TempDir::new("lock-child-holder");
    let daemon = open_seeded(&dir);
    daemon.shutdown();
    drop(daemon);

    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.0.join(LOCK_FILE))
        .expect("open lock file");
    held.try_lock().expect("lock is free after shutdown");
    let mut child = std::process::Command::new("sleep")
        .arg("0.3")
        .stdin(std::process::Stdio::from(held))
        .spawn()
        .expect("spawn lock-holding child");

    let reopened = AkortDaemon::open(
        DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(11, 0)))),
    )
    .expect("reopen must wait out a transient inherited lock fd");
    child.wait().expect("child exits");
    reopened.shutdown();
}

#[tokio::test]
async fn state_dir_0700_and_exclusive_lock_blocks_second_daemon() {
    let base = if std::env::temp_dir().as_os_str().len() > 50 {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let suffix = &uuid::Uuid::now_v7().simple().to_string()[..12];
    let path = base.join(format!("akort-lock-{suffix}"));
    std::fs::create_dir_all(&path).expect("create short temp dir");
    let dir = TempDir(path);
    let daemon1 = open_seeded(&dir);
    let token1 = daemon1.owner_session_token().to_owned();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(&dir.0)
            .expect("dir metadata")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        let lock_mode = std::fs::metadata(dir.0.join(LOCK_FILE))
            .expect("lock metadata")
            .permissions()
            .mode();
        assert_eq!(lock_mode & 0o777, 0o600);
    }

    let err = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .err()
    .expect("second daemon in same state_dir must fail fast");
    assert!(
        err.to_string().contains("already locked"),
        "unexpected lock error: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.0.join(SESSION_TOKEN_FILE)).expect("session token"),
        token1,
        "failed second daemon must not overwrite active session.token"
    );

    #[cfg(unix)]
    {
        let sock_path = dir.0.join(UNIX_SOCKET_FILE);
        let listener = crate::server::bind_uds(&sock_path)
            .await
            .expect("first bind_uds");
        let second_bind = crate::server::bind_uds(&sock_path)
            .await
            .expect_err("second bind_uds must refuse active socket");
        assert!(
            second_bind.to_string().contains("already active"),
            "unexpected bind_uds error: {second_bind}"
        );
        drop(listener);
        let _ = std::fs::remove_file(&sock_path);
    }

    daemon1.shutdown();
    let daemon3 = open_seeded(&dir);
    daemon3.shutdown();
}

#[test]
fn an_activation_that_starts_while_an_open_waits_for_akortd_lock_wins() {
    let dir = TempDir::new("open-race");
    akort_daemon_kernel::ipc::open_verified_state_dir(&dir.0).expect("state dir");
    let mut racing = None;
    let refused = lock_state_dir_for_open(&dir.0, |state_dir| {
        let lock = acquire_state_lock(state_dir)?;
        racing = Some(
            akort_daemon_updater::updater::activate::acquire_update_lock(
                state_dir,
                update_lock_state(state_dir),
            )?,
        );
        Ok(lock)
    })
    .expect_err("the post-lock check refuses");
    assert!(
        refused
            .to_string()
            .contains("update activation is in progress"),
        "{refused}"
    );
    assert!(
        acquire_state_lock(&dir.0).is_ok(),
        "the refused open released akortd.lock"
    );
    drop(racing);
    let interrupted = AkortDaemon::open(DaemonConfig::new(&dir.0))
        .err()
        .expect("an unrecovered rollback refuses the open");
    assert!(
        interrupted.to_string().contains("must be rolled back"),
        "{interrupted}"
    );
}
