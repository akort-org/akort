use super::*;

#[tokio::test]
async fn remove_import_gate_blocks_on_local_work_without_mutating() {
    let state = TempDir::new("import-w3a-gate-state");
    let source = TempDir::new("import-w3a-gate-src");
    let workspaces = TempDir::new("import-w3a-gate-ws");
    let repo_dir = workspaces.0.join("repo-a");
    std::fs::create_dir_all(repo_dir.join(".git")).expect("git");
    let plain_dir = workspaces.0.join("plain-b");
    std::fs::create_dir_all(&plain_dir).expect("plain");
    let repo_root = std::fs::canonicalize(&repo_dir)
        .expect("canon")
        .to_string_lossy()
        .into_owned();
    let plain_root = std::fs::canonicalize(&plain_dir)
        .expect("canon")
        .to_string_lossy()
        .into_owned();
    let missing_root = workspaces.0.join("missing").to_string_lossy().into_owned();
    let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

    let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open");
    let id = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(&daemon, 0),
                source_ref: ref_of("t3_code", &root),
            },
        )
        .await
        .expect("preview")
        .result
        .expect("ref")
        .id;
    daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(&daemon, 1),
                manifest_ref: ref_of(MANIFESTS, &id),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: Vec::new(),
            },
        )
        .await
        .expect("stage");
    let mission_ref = daemon
        .submit(
            &owner(),
            v1::CommitImportRequest {
                meta: cmd_meta(&daemon, 2),
                manifest_ref: ref_of(MANIFESTS, &id),
            },
        )
        .await
        .expect("commit")
        .result
        .expect("mission");
    let root_id = daemon.read(|s| {
        s.get::<v1::Mission>(&mission_ref.id)
            .unwrap()
            .root_id
            .clone()
    });

    // Insert a live session handle row: remove_import must gate-block without deleting anything.
    daemon
        .host({
            let root_id = root_id.clone();
            move |tx| {
                tx.sql()
                    .execute(
                        "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state)
                             VALUES (?1, 'claude', 'claude', 'acct-1', 'warm')",
                        rusqlite::params![root_id],
                    )
                    .expect("insert handle");
                Ok(())
            }
        })
        .await
        .expect("host")
        .expect("ok");

    let blocked = daemon
        .submit(
            &owner(),
            v1::RemoveImportRequest {
                meta: cmd_meta(&daemon, 3),
                copy_ref: Some(mission_ref.clone()),
            },
        )
        .await
        .expect("remove blocked");
    assert_eq!(
        blocked.issue.and_then(|i| i.code),
        Some(IssueCode::GateBlocked as i32)
    );
    daemon.read(|s| {
        assert_eq!(s.rows::<v1::Mission>().len(), 2);
        assert_eq!(s.rows::<v1::Project>().len(), 3);
        assert_eq!(s.rows::<v1::McpServer>().len(), 2);
    });

    // Closing the session handle allows atomic removal to succeed.
    daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "UPDATE session_handles SET state = 'closed' WHERE agent_id = ?1",
                    rusqlite::params![root_id],
                )
                .expect("close handle");
            Ok(())
        })
        .await
        .expect("host")
        .expect("ok");
    let ok = daemon
        .submit(
            &owner(),
            v1::RemoveImportRequest {
                meta: cmd_meta(&daemon, 3),
                copy_ref: Some(mission_ref),
            },
        )
        .await
        .expect("remove ok");
    assert_completed(&ok);
    daemon.read(|s| {
        assert!(s.rows::<v1::Mission>().is_empty());
        assert!(s.rows::<v1::Project>().is_empty());
        assert!(s.rows::<v1::McpServer>().is_empty());
    });
    daemon.shutdown();
}
