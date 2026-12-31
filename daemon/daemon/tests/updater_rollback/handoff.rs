//! The resume handoff, the resume list in the Store, and the forge credential across an update.

use super::*;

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
