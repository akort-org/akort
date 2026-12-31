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
    assert!(lock.activation_committed);
    assert_eq!(
        lock.pre_update_schema_version,
        Some(LATEST_SCHEMA_VERSION as u32)
    );
    let snapshot = lock.pre_update_db_sha256.clone().expect("snapshot digest");
    assert_eq!(
        sha256_file_hex(&fx.state_dir.join(PRE_UPDATE_DB_FILE)).expect("pre-update"),
        snapshot
    );
    fx.assert_all_new();
    fx.assert_swapping_with_old_saved();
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
    fx.assert_all_new();
    fx.assert_settled();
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
    fx.assert_all_old();
    fx.assert_settled();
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
    assert!(!lock.activation_committed);
    fx.assert_all_new();
    fx.assert_swapping_with_old_saved();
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
    fx.assert_all_old();
    fx.assert_settled();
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
    fx.assert_all_new();
    fx.assert_settled();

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
    fx.assert_all_old();
    fx.assert_settled();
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
