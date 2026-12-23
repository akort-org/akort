use super::*;

#[test]
fn only_an_empty_unblocked_wal_counts_as_truncated() {
    assert!(wal_truncated(0, 0, 0));
    assert!(!wal_truncated(0, 7, 7), "remaining frames fail closed");
    assert!(!wal_truncated(0, 7, 3));
    assert!(!wal_truncated(1, 0, 0));
    assert!(!wal_truncated(0, -1, -1), "a non-WAL database fails closed");
}

#[test]
fn a_truncate_checkpoint_of_a_written_wal_leaves_it_empty() {
    let dir = std::env::temp_dir().join(format!("akort-wal-empty-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(DATABASE_FILE);
    let mut conn = Connection::open(&path).expect("open");
    configure(&conn).expect("configure");
    migrate(&mut conn).expect("migrate");
    set_meta(&conn, "wal.probe", "1").expect("write a frame");
    checkpoint_truncate(&conn).expect("an unblocked truncate empties the WAL");
    let wal = std::fs::metadata(dir.join(format!("{DATABASE_FILE}-wal"))).map(|m| m.len());
    assert!(matches!(wal, Ok(0) | Err(_)), "WAL left {wal:?} bytes");
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn blocked_wal_checkpoint_keeps_credential_scrub_pending() {
    let dir = std::env::temp_dir().join(format!("akort-scrub-busy-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(DATABASE_FILE);

    let mut writer = Connection::open(&path).expect("open writer");
    configure(&writer).expect("configure");
    writer
        .busy_timeout(std::time::Duration::from_millis(50))
        .expect("short busy timeout");
    migrate(&mut writer).expect("migrate");
    set_meta(&writer, CREDENTIAL_SCRUB_PENDING_KEY, "1").expect("mark scrub pending");

    let reader = Connection::open(&path).expect("open reader");
    reader
        .execute_batch("BEGIN; SELECT value FROM meta;")
        .expect("hold wal read snapshot");

    let err =
        compact_after_scrub_conn(&writer).expect_err("blocked wal_checkpoint(TRUNCATE) must fail");
    assert!(
        err.to_string().contains("busy=1"),
        "expected busy=1 from wal_checkpoint(TRUNCATE), got: {err}"
    );
    assert_eq!(
        read_meta(&writer, CREDENTIAL_SCRUB_PENDING_KEY).expect("read meta"),
        Some("1".to_owned()),
        "blocked checkpoint must keep credential_scrub_pending='1'"
    );

    reader.execute_batch("COMMIT;").expect("release snapshot");
    drop(reader);

    compact_after_scrub_conn(&writer).expect("retry succeeds once reader closes");
    assert_eq!(
        read_meta(&writer, CREDENTIAL_SCRUB_PENDING_KEY).expect("read meta"),
        Some("0".to_owned()),
        "verified checkpoint clears credential_scrub_pending='0'"
    );

    drop(writer);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn writer_mailbox_is_bounded_and_drains_admitted_jobs_on_shutdown() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = std::env::temp_dir().join(format!("akort-mailbox-drain-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Arc::new(
        Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env-test"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store"),
    );
    assert_eq!(store.permits.available_permits(), MAILBOX_DEPTH);

    let completed = Arc::new(AtomicUsize::new(0));
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let (started_tx, started_rx) = oneshot::channel::<()>();

    // Submit the blocking job through Store::run so subsequent Store::run calls queue behind it.
    let gate_done = completed.clone();
    let store_first = store.clone();
    let first_task = tokio::spawn(async move {
        store_first
            .run(move |_writer| {
                let _ = started_tx.send(());
                let _ = gate_rx.recv();
                gate_done.fetch_add(1, Ordering::AcqRel);
                Ok::<_, DaemonError>(())
            })
            .await
    });
    started_rx.await.expect("writer picked up first job");

    let mut queued_tasks = Vec::new();
    for _ in 0..8 {
        let store_q = store.clone();
        let done = completed.clone();
        queued_tasks.push(tokio::spawn(async move {
            store_q
                .run(move |_writer| {
                    done.fetch_add(1, Ordering::AcqRel);
                    Ok::<_, DaemonError>(())
                })
                .await
        }));
    }
    // Wait until all 8 queued Store::run calls have acquired bounded mailbox permits.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while store.permits.available_permits() != MAILBOX_DEPTH - 9 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all 8 queued jobs admitted into bounded mailbox");

    let store_for_shutdown = store.clone();
    let shutdown_thread = std::thread::spawn(move || {
        store_for_shutdown.shutdown();
    });
    // Confirm shutdown has closed admission BEFORE unblocking the writer thread.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !store.permits.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown closes mailbox admission");

    let rejected_mid_drain = store.run(|_| Ok::<_, DaemonError>(())).await;
    assert!(matches!(
        rejected_mid_drain,
        Err(DaemonError::WriterStopped)
    ));

    // Unblock the writer: shutdown must drain all 8 already-admitted jobs before joining.
    gate_tx.send(()).expect("unblock writer");
    shutdown_thread.join().expect("shutdown finishes");

    assert_eq!(completed.load(Ordering::Acquire), 9);
    assert!(first_task.await.expect("join first").is_ok());
    for task in queued_tasks {
        assert!(task.await.expect("join queued").is_ok());
    }
    let rejected = store.run(|_| Ok::<_, DaemonError>(())).await;
    assert!(matches!(rejected, Err(DaemonError::WriterStopped)));

    let _ = std::fs::remove_dir_all(&dir);
}
