use super::*;

#[tokio::test]
async fn a_committed_activation_drains_snapshots_swaps_preflights_and_recovers_forward_once() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("happy", "upd-happy");
    let daemon = open_predecessor(&fx, None);
    let session_token = std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token");
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::Pass);

    run_activation(&fx.plan, &hooks)
        .await
        .expect("activation commits");
    assert_eq!(
        hooks.calls(),
        [
            "close_admission:refusing",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "launch",
        ]
    );

    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("the committed lock stays until forward recovery");
    assert!(lock.activation_committed && lock.binary_swapped);
    assert_eq!(
        lock.pre_update_schema_version,
        Some(LATEST_SCHEMA_VERSION as u32)
    );
    let snapshot = lock.pre_update_db_sha256.clone().expect("snapshot digest");
    assert_eq!(
        sha256_file_hex(&fx.state_dir.join(PRE_UPDATE_DB_FILE)).expect("pre-update"),
        snapshot
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes()
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), PREDECESSOR_BINARY);
    assert_eq!(
        std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token"),
        session_token
    );

    let handoff = read_resume_handoff(&fx.state_dir)
        .expect("handoff")
        .expect("handoff written");
    assert_eq!(
        handoff.pre_update_db_sha256.as_deref(),
        Some(snapshot.as_str())
    );
    assert_eq!(
        handoff.entries,
        [
            UpdateResumeEntry {
                runtime_kind: Some("claude".into()),
                hibernated: true,
                ..UpdateResumeEntry::for_agent(AGENT_1)
            },
            UpdateResumeEntry {
                runtime_kind: Some("codex".into()),
                control_channel_uri: Some(HOST_CHANNEL.into()),
                session_bind_token: Some(BIND_TOKEN.into()),
                ..UpdateResumeEntry::for_agent(AGENT_2)
            },
        ],
        "the multiplexed host channel and the hibernated session both carry over"
    );
    let listed = resume_list(&fx.db(), "upd-happy");
    assert!(
        listed.activation_committed_at_ms.is_some(),
        "the DB recorded the commit"
    );
    assert_eq!(
        listed.agents,
        [(AGENT_1.to_owned(), None), (AGENT_2.to_owned(), None)]
    );
    assert_eq!(resume_outbox(&fx.db(), "upd-happy"), both_agents("pending"));

    let state = match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot") {
        BootRecovery::ForwardPending(state) => state,
        other => panic!("expected forward recovery, got {other:?}"),
    };
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    let candidate = open_daemon(&fx.state_dir, None);
    let boot = BootHooks::new(candidate.clone());
    assert_eq!(
        recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("forward"),
        2
    );
    assert_eq!(
        recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("replay"),
        0,
        "auto-resume is idempotent"
    );
    assert_eq!(boot.resumed(), [AGENT_1, AGENT_2]);
    assert!(
        resume_list(&fx.db(), "upd-happy")
            .agents
            .iter()
            .all(|(_, resumed)| resumed.is_some())
    );
    assert_eq!(resume_outbox(&fx.db(), "upd-happy"), both_agents("done"));
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert!(
        read_resume_handoff(&fx.state_dir)
            .expect("handoff")
            .is_none()
    );
    assert!(!is_activation_locked(&fx.state_dir));
    let status = candidate
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status_of(&status),
        (Some(v1::UpdatePhase::Idle as i32), None, None)
    );
    shutdown(candidate);
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

#[tokio::test]
async fn a_post_migration_failure_before_commit_restores_db_binary_and_keeps_the_resume_journal() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("precommit", "upd-pre");
    let daemon = open_predecessor(&fx, None);
    let session_token = std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token");
    let (schema, checksums, receipts) = {
        let conn = read_only(&fx.db());
        (
            all_rows(&conn, SCHEMA),
            all_rows(&conn, CHECKSUMS),
            all_rows(
                &conn,
                "SELECT * FROM receipts ORDER BY actor, environment_id, client_request_id",
            ),
        )
    };
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::FailAfterMigration);

    let error = run_activation(&fx.plan, &hooks)
        .await
        .expect_err("preflight fails");
    assert!(
        error.to_string().contains("candidate health check failed"),
        "{error}"
    );
    assert_eq!(
        hooks.calls(),
        [
            "close_admission:refusing",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ]
    );

    assert!(!fx.sidecar("-wal").exists(), "candidate WAL is deleted");
    assert!(!fx.sidecar("-shm").exists(), "candidate SHM is deleted");
    assert!(
        !fx.state_dir.join(PRE_UPDATE_DB_FILE).exists(),
        "snapshot renamed into place"
    );
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists(), "akortd.prev renamed back");
    assert_eq!(
        std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token"),
        session_token
    );
    assert_no_runtime_artifacts(&fx.state_dir);
    let handoff = read_resume_handoff(&fx.state_dir)
        .expect("handoff")
        .expect("the resume journal survives a rollback");
    let conn = read_only(&fx.db());
    assert_eq!(all_rows(&conn, SCHEMA), schema, "exact schema");
    assert_eq!(
        all_rows(&conn, CHECKSUMS),
        checksums,
        "exact schema_migrations"
    );
    assert_eq!(
        all_rows(
            &conn,
            "SELECT * FROM receipts ORDER BY actor, environment_id, client_request_id"
        ),
        receipts,
        "no receipt acks reached the restored state"
    );
    drop(conn);
    assert_eq!(
        meta(&fx.db(), CANDIDATE_WRITE_KEY),
        None,
        "no candidate boot write"
    );
    let state = updater_state(&fx.db());
    assert_eq!(
        state["phase"],
        v1::UpdatePhase::RolledBack as i32,
        "durably RolledBack"
    );
    assert!(state["active_update_id"].is_null() && state["pending_daemon_activation"].is_null());
    assert_eq!(
        resume_outbox(&fx.db(), "upd-pre"),
        both_agents("done"),
        "no later daemon replays a rolled-back update's intents"
    );
    assert_eq!(handoff.pending().count(), 2);
    assert_eq!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::NormalBoot
    );

    let restarted = open_daemon(&fx.state_dir, None);
    let boot = BootHooks::new(restarted.clone());
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("resume"),
        2
    );
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("replay"),
        0
    );
    assert_eq!(
        boot.resumed(),
        [AGENT_1, AGENT_2],
        "each agent resumes exactly once"
    );
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
    drop(boot);

    let status = restarted
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status_of(&status),
        (Some(v1::UpdatePhase::RolledBack as i32), None, None)
    );
    shutdown(restarted);
}

#[tokio::test]
async fn a_crash_before_commit_rolls_a_migrated_db_and_binary_back_on_boot() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("crash-precommit", "upd-crash-pre");
    let before = seed_predecessor(&fx.db(), "upd-crash-pre");
    let hooks = LiveHooks::new(&fx, None, Preflight::PassLeavingWal)
        .with_fault(ActivationFaultPoint::AfterPreflight, FaultAction::Crash);

    let error = run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    assert!(error.to_string().contains("crashed"), "{error}");
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("left behind");
    assert!(!lock.activation_committed && lock.binary_swapped);
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes()
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), PREDECESSOR_BINARY);
    assert_eq!(
        schema_of(&fx.db()),
        LATER_SCHEMA_VERSION,
        "the candidate migrated before it died"
    );
    assert!(has_table(&read_only(&fx.db()), LATER_TABLE));
    assert_eq!(main_file_schema(&fx.db()), LATEST_SCHEMA_VERSION);
    assert!(fx.sidecar("-wal").exists() && fx.sidecar("-shm").exists());
    assert!(matches!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::RecoverRollback(state) if !state.activation_committed
    ));

    match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
        BootRecovery::RolledBack {
            relaunch_required,
            state,
        } => {
            assert!(
                relaunch_required,
                "the candidate image relaunches the predecessor"
            );
            assert_eq!(state.update_id, "upd-crash-pre");
        }
        other => panic!("expected a rollback, got {other:?}"),
    }
    assert_predecessor_restored(&fx, &before);
    assert!(!fx.sidecar("-wal").exists() && !fx.sidecar("-shm").exists());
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
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

#[tokio::test]
async fn a_crash_after_commit_recovers_forward_and_never_re_resumes_an_agent() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("crash-postcommit", "upd-crash-post");
    let daemon = open_predecessor(&fx, None);
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterCommit, FaultAction::Crash);

    run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    assert_eq!(hooks.calls().last().map(String::as_str), Some("preflight"));
    assert!(matches!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::RecoverForward(state) if state.activation_committed
    ));
    let state = match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot") {
        BootRecovery::ForwardPending(state) => state,
        other => panic!("a committed activation never rolls back, got {other:?}"),
    };
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes()
    );

    let candidate = open_daemon(&fx.state_dir, None);
    assert!(
        candidate
            .complete_update_agent_resume("upd-crash-post", AGENT_1)
            .await
            .expect("agent-1 resumed before the crash")
    );
    let torn = read_resume_handoff(&fx.state_dir)
        .expect("handoff")
        .expect("kept");
    assert_eq!(
        torn.pending()
            .map(|entry| entry.agent_id.as_str())
            .collect::<Vec<_>>(),
        [AGENT_1, AGENT_2],
        "the crash hit between the SQLite mark and the handoff write"
    );
    let boot = BootHooks::new(candidate.clone());
    assert_eq!(
        recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("forward"),
        1
    );
    assert_eq!(boot.resumed(), [AGENT_2], "agent-1 is never resumed twice");
    let listed = resume_list(&fx.db(), "upd-crash-post");
    assert!(listed.agents.iter().all(|(_, resumed)| resumed.is_some()));
    assert_eq!(
        resume_outbox(&fx.db(), "upd-crash-post"),
        both_agents("done")
    );
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert!(
        read_resume_handoff(&fx.state_dir)
            .expect("handoff")
            .is_none()
    );
    assert_eq!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::NormalBoot
    );
    shutdown(candidate);
}

#[tokio::test]
async fn a_migrated_snapshot_rolls_back_exactly_and_its_handoff_resumes_each_agent_once() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f166", "upd-f166");
    let before = seed_predecessor(&fx.db(), "upd-f166");
    let hooks = LiveHooks::new(&fx, None, Preflight::FailAfterCheckpoint);

    run_activation(&fx.plan, &hooks)
        .await
        .expect_err("candidate fails");
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ]
    );
    assert_predecessor_restored(&fx, &before);
    assert!(!fx.sidecar("-wal").exists() && !fx.sidecar("-shm").exists());
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );

    let handoff = read_resume_handoff(&fx.state_dir)
        .expect("digest verifies")
        .expect("handoff survives");
    assert_eq!(handoff.update_id, "upd-f166");
    assert_eq!(
        handoff.pre_update_db_sha256,
        hooks.snapshot_sha256.lock().clone(),
        "the handoff is bound to the snapshot that was restored"
    );
    assert_eq!(
        handoff
            .entries
            .iter()
            .map(|e| e.agent_id.as_str())
            .collect::<Vec<_>>(),
        [AGENT_1, AGENT_2],
        "duplicate agents collapse"
    );

    let restored = open_daemon(&fx.state_dir, None);
    let crashing = BootHooks::crashing_on(restored.clone(), AGENT_2);
    resume_pending_handoff_after_rollback(&fx.state_dir, &crashing)
        .await
        .expect_err("crash mid-resume");
    assert_eq!(crashing.resumed(), [AGENT_1]);
    let mid = read_resume_handoff(&fx.state_dir)
        .expect("read")
        .expect("kept");
    assert!(mid.entries[0].resumed_at_ms.is_some() && mid.entries[1].resumed_at_ms.is_none());
    drop(crashing);
    shutdown(restored);

    let restarted = open_daemon(&fx.state_dir, None);
    let retry = BootHooks::new(restarted.clone());
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &retry)
            .await
            .expect("retry"),
        1
    );
    assert_eq!(retry.resumed(), [AGENT_2], "only the unresumed agent runs");
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
    assert_eq!(resume_outbox(&fx.db(), "upd-f166"), both_agents("done"));
    drop(retry);
    shutdown(restarted);
    assert_eq!(schema_of(&fx.db()), LATEST_SCHEMA_VERSION);
}

#[tokio::test]
async fn a_partly_resumed_handoff_imports_into_the_restored_store_and_resumes_the_rest() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f166-import", "upd-import");
    let before = seed_predecessor(&fx.db(), "upd-import");
    let hooks = LiveHooks::new(&fx, None, Preflight::FailAfterMigration);
    run_activation(&fx.plan, &hooks)
        .await
        .expect_err("candidate fails");
    assert_predecessor_restored(&fx, &before);
    let entities = all_rows(&read_only(&fx.db()), ENTITIES);
    assert!(
        mark_handoff_agent_resumed(&fx.state_dir, "upd-import", AGENT_1, 77)
            .expect("agent-1 resumed, but this store never recorded it")
    );
    let partial = read_resume_handoff(&fx.state_dir)
        .expect("read")
        .expect("kept");
    assert_eq!(partial.entries[0].resumed_at_ms, Some(77));
    assert!(partial.entries[1].resumed_at_ms.is_none());

    assert!(
        !fx.state_dir.join(UPDATE_LOCK_FILE).exists(),
        "no update lock exists on this path"
    );
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
    let candidate = open_daemon(&fx.state_dir, None);
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    let boot = BootHooks::new(candidate.clone());
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("import without a trigger abort"),
        1
    );
    assert_eq!(boot.resumed(), [AGENT_2], "agent-1 is never resumed twice");
    assert!(
        read_resume_handoff(&fx.state_dir).expect("read").is_none(),
        "the completed handoff is removed"
    );
    let listed = resume_list(&fx.db(), "upd-import");
    assert_eq!(listed.agents[0], (AGENT_1.to_owned(), Some(77)));
    assert!(listed.agents[1].1.is_some());
    assert_eq!(
        resume_outbox(&fx.db(), "upd-import"),
        [(AGENT_2.to_owned(), "done".to_owned())],
        "agent-1 never gets a resume intent"
    );
    assert_eq!(
        candidate
            .import_update_resume_handoff(
                "upd-import",
                &partial.entries,
                listed.activation_committed_at_ms
            )
            .await
            .expect("re-import"),
        0,
        "a replayed import is a no-op"
    );
    assert!(
        candidate
            .list_pending_update_resume_agents("upd-import")
            .await
            .expect("pending")
            .is_empty()
    );
    assert_eq!(
        all_rows(
            &read_only(&fx.db()),
            "SELECT * FROM entities WHERE kind IN ('missions', 'agents') ORDER BY kind, id"
        ),
        entities
    );
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("replay"),
        0
    );
    assert_eq!(boot.resumed(), [AGENT_2]);
    shutdown(candidate);
}

#[tokio::test]
async fn a_tampered_or_foreign_handoff_fails_closed() {
    let _serial = SERIAL.lock().await;
    let root = TempDir::new("tamper");
    let handoff = UpdateResumeHandoff::new("upd-t", ENV, fixed_entries(), 3).expect("handoff");
    write_resume_handoff(&root.0, &handoff).expect("write");
    let path = root.0.join(UPDATE_RESUME_HANDOFF_FILE);
    let genuine = std::fs::read_to_string(&path).expect("read");

    std::fs::write(&path, genuine.replace(AGENT_2, "agent-x")).expect("forge");
    assert!(matches!(
        read_resume_handoff(&root.0),
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert!(mark_handoff_agent_resumed(&root.0, "upd-t", AGENT_1, 9).is_err());

    std::fs::write(
        &path,
        genuine.replace(HOST_CHANNEL, "unix:///tmp/evil.sock"),
    )
    .expect("forge");
    assert!(
        read_resume_handoff(&root.0).is_err(),
        "a redirected host channel is rejected"
    );

    let mut foreign: serde_json::Value = serde_json::from_str(&genuine).expect("json");
    foreign["schema_version"] = 99.into();
    std::fs::write(&path, foreign.to_string()).expect("forge");
    assert!(read_resume_handoff(&root.0).is_err());

    let mut resumed: serde_json::Value = serde_json::from_str(&genuine).expect("json");
    resumed["entries"][1]["resumed_at_ms"] = 5.into();
    std::fs::write(&path, resumed.to_string()).expect("forge");
    assert!(
        matches!(
            read_resume_handoff(&root.0),
            Err(DaemonError::QuarantineRejected(_))
        ),
        "a forged resume time fails integrity_sha256"
    );

    let mut moved: serde_json::Value = serde_json::from_str(&genuine).expect("json");
    moved["environment_id"] = "env-foreign".into();
    std::fs::write(&path, moved.to_string()).expect("forge");
    assert!(
        matches!(
            read_resume_handoff(&root.0),
            Err(DaemonError::QuarantineRejected(_))
        ),
        "an edited environment_id fails integrity_sha256"
    );

    std::fs::write(&path, &genuine).expect("restore");
    assert_eq!(read_resume_handoff(&root.0).expect("read"), Some(handoff));

    let state_dir = root.0.join("state");
    let daemon = open_daemon(&state_dir, None);
    let foreign =
        UpdateResumeHandoff::new("upd-foreign", "env-foreign", fixed_entries(), 3).expect("sealed");
    write_resume_handoff(&state_dir, &foreign).expect("write");
    assert_eq!(
        read_resume_handoff(&state_dir).expect("sealed and intact"),
        Some(foreign)
    );
    let boot = BootHooks::new(daemon.clone());
    assert!(
        matches!(
            resume_pending_handoff_after_rollback(&state_dir, &boot).await,
            Err(DaemonError::QuarantineRejected(_))
        ),
        "a validly sealed handoff of another environment is rejected"
    );
    assert!(boot.resumed().is_empty());
    assert!(state_dir.join(UPDATE_RESUME_HANDOFF_FILE).exists());

    let own = UpdateResumeHandoff::new("upd-own", ENV, fixed_entries(), 3).expect("sealed");
    write_resume_handoff(&state_dir, &own).expect("write");
    assert_eq!(
        resume_pending_handoff_after_rollback(&state_dir, &boot)
            .await
            .expect("the same handoff bound to this environment resumes"),
        2
    );
    assert_eq!(boot.resumed(), [AGENT_1, AGENT_2]);
    shutdown(daemon);
}

#[tokio::test]
async fn the_resume_list_and_its_outbox_commit_atomically_and_settle_idempotently() {
    let _serial = SERIAL.lock().await;
    let root = TempDir::new("f170");
    let state_dir = root.0.join("state");
    let daemon = open_daemon(&state_dir, None);
    let db = state_dir.join(DATABASE_FILE);
    assert!(!akort_daemon_kernel::outbox::is_agent_outbox_kind(
        UPDATE_RESUME_OUTBOX_KIND
    ));

    for _ in 0..2 {
        daemon
            .record_update_resume_entries("upd-f170", &fixed_entries())
            .await
            .expect("duplicates collapse instead of failing");
    }
    let listed = resume_list(&db, "upd-f170");
    assert_eq!(
        listed.agents,
        [(AGENT_1.to_owned(), None), (AGENT_2.to_owned(), None)]
    );
    assert_eq!(resume_outbox(&db, "upd-f170"), both_agents("pending"));
    let first: storage::UpdateResumeIntent = serde_json::from_slice(
        &read_only(&db)
            .query_row(
                "SELECT payload FROM outbox WHERE intent_key = ?1",
                params![storage::update_resume_intent_key("upd-f170", AGENT_1)],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .expect("payload"),
    )
    .expect("intent");
    assert_eq!(
        first.entry,
        fixed_entries()[0],
        "the first entry per agent wins"
    );

    daemon
        .record_update_resume_entries(
            "upd-f170-bad",
            &[
                UpdateResumeEntry::for_agent("x"),
                UpdateResumeEntry::for_agent(""),
            ],
        )
        .await
        .expect_err("an empty agent id refuses the whole list");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM update_activations WHERE update_id = 'upd-f170-bad'"
        ) + count(
            &db,
            "SELECT COUNT(*) FROM update_resume_list WHERE update_id = 'upd-f170-bad'"
        ),
        0
    );
    assert!(
        resume_outbox(&db, "upd-f170-bad").is_empty(),
        "no partial list"
    );

    storage::ensure_update_activation_committed(&raw(&db), "upd-f170", 3).expect("commit");
    assert_eq!(
        resume_list(&db, "upd-f170").activation_committed_at_ms,
        Some(3)
    );
    let pending = |daemon: Arc<AkortDaemon>| async move {
        daemon
            .list_pending_update_resume_agents("upd-f170")
            .await
            .expect("pending")
            .into_iter()
            .map(|entry| entry.agent_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        pending(daemon.clone()).await,
        [AGENT_1, AGENT_2],
        "a crash before settling loses nothing"
    );
    assert!(
        daemon
            .complete_update_agent_resume("upd-f170", AGENT_1)
            .await
            .expect("first")
    );
    assert!(
        !daemon
            .complete_update_agent_resume("upd-f170", AGENT_1)
            .await
            .expect("replay")
    );
    assert_eq!(
        pending(daemon.clone()).await,
        [AGENT_2],
        "a crash after settling never duplicates"
    );
    assert_eq!(
        resume_outbox(&db, "upd-f170"),
        [
            (AGENT_1.to_owned(), "done".to_owned()),
            (AGENT_2.to_owned(), "pending".to_owned())
        ]
    );
    assert!(
        daemon
            .complete_update_agent_resume("upd-f170", AGENT_2)
            .await
            .expect("second")
    );
    assert!(pending(daemon.clone()).await.is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_forge_credential_survives_rollback_and_is_rewritten_only_after_commit() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f425", "upd-f425-a");
    let vault = Arc::new(MemoryVault::new());
    let seeded = vault_record("env:GH_TOKEN", "ghp_seeded");
    vault
        .put(&token_key(GITHUB), seeded.as_bytes())
        .await
        .expect("seed token");
    let raw_token = || {
        let vault = vault.clone();
        async move {
            vault
                .get(&token_key(GITHUB))
                .await
                .expect("vault")
                .map(|bytes| bytes.to_vec())
        }
    };
    let provisioned_from_env = ForgeCredentialStatus::Provisioned {
        forge: GITHUB.into(),
        source: ForgeCredentialSource::Env("GH_TOKEN".into()),
    };

    let daemon = open_predecessor(&fx, Some(&vault));
    assert_eq!(
        forge_credential_status(&daemon, GITHUB).await,
        provisioned_from_env
    );
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::FailAfterMigration);
    run_activation(&fx.plan, &hooks)
        .await
        .expect_err("rolled back");
    assert_eq!(raw_token().await.as_deref(), Some(seeded.as_bytes()));
    let restarted = open_daemon(&fx.state_dir, Some(&vault));
    assert_eq!(
        forge_credential_status(&restarted, GITHUB).await,
        provisioned_from_env
    );
    shutdown(restarted);
    assert_eq!(raw_token().await.as_deref(), Some(seeded.as_bytes()));

    put_meta(
        &fx.db(),
        UPDATER_STATE_KEY,
        &updater_state_json(Some("upd-f425-b"), v1::UpdatePhase::Draining),
    );
    let daemon = open_daemon(&fx.state_dir, Some(&vault));
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::Pass);
    run_activation(&fx.with_update("upd-f425-b"), &hooks)
        .await
        .expect("committed");
    assert_eq!(
        raw_token().await.as_deref(),
        Some(seeded.as_bytes()),
        "nothing before the commit point rewrites the vault"
    );
    let state = match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot") {
        BootRecovery::ForwardPending(state) => state,
        other => panic!("expected forward recovery, got {other:?}"),
    };
    let candidate = open_daemon(&fx.state_dir, Some(&vault));
    recover_forward_after_commit(&fx.state_dir, &state, &BootHooks::new(candidate.clone()))
        .await
        .expect("forward");
    let token_file = fx.root.0.join("forge.token");
    std::fs::write(&token_file, "ghp_rotated").expect("token file");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600))
            .expect("owner-only token file");
    }
    let token_path = token_file.to_str().expect("utf8").to_owned();
    provision_forge_tokens(
        &candidate,
        &BTreeMap::from([(GITHUB.to_owned(), SecretRef::File(token_path.clone()))]),
    )
    .await
    .expect("provision after commit");
    assert_eq!(
        raw_token().await,
        Some(format!("akort-forge-v1\nfile:{token_path}\nghp_rotated").into_bytes()),
        "the new record is written after the commit"
    );
    assert_eq!(
        forge_credential_status(&candidate, GITHUB).await,
        ForgeCredentialStatus::Provisioned {
            forge: GITHUB.into(),
            source: ForgeCredentialSource::File(token_path),
        }
    );
    shutdown(candidate);
}
