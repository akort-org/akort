use super::grants::wave4_db;
use super::*;

fn resume_store(name: &str) -> (std::path::PathBuf, Store) {
    let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-resume"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |writer| {
            writer.conn.execute_batch(
                "CREATE TRIGGER refuse_poison_intent BEFORE INSERT ON outbox WHEN NEW.target_id = 'agent-poison'
                 BEGIN SELECT RAISE(ABORT, 'poison'); END;",
            )?;
            Ok(())
        },
    )
    .expect("open store");
    (dir, store)
}

/// Puts a resume list in one host tx; `reject_after` rejects that tx after a successful put.
async fn put_resume(
    store: &Store,
    update_id: &str,
    agents: &[&str],
    reject_after: bool,
) -> Result<(), DaemonError> {
    let update_id = update_id.to_owned();
    let agents: Vec<String> = agents.iter().map(|agent| (*agent).to_owned()).collect();
    let outcome = store
        .run(move |writer| {
            writer.internal(move |tx| {
                let put = put_update_resume_list(tx, &update_id, &agents, 10);
                if reject_after && put.is_ok() {
                    return Err(crate::error::invalid());
                }
                Ok(put)
            })
        })
        .await??;
    match outcome {
        Ok(put) => put,
        Err(rejection) => Err(DaemonError::Rejected(rejection)),
    }
}

/// `(update_activations, update_resume_list, resume intents)` row counts.
async fn resume_counts(store: &Store) -> (i64, i64, i64) {
    store
        .read_sql(|conn| {
            let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0));
            Ok((
                count("SELECT COUNT(*) FROM update_activations")?,
                count("SELECT COUNT(*) FROM update_resume_list")?,
                conn.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = ?1",
                    params![UPDATE_RESUME_OUTBOX_KIND],
                    |row| row.get(0),
                )?,
            ))
        })
        .await
        .expect("counts")
}

#[tokio::test]
async fn duplicate_resume_agents_list_once_with_one_intent_each() {
    let (dir, store) = resume_store("resume-dup");
    put_resume(&store, "upd-1", &["agent-2", "agent-1", "agent-2"], false)
        .await
        .expect("duplicates collapse");
    assert_eq!(resume_counts(&store).await, (1, 2, 2));
    put_resume(&store, "upd-1", &["agent-2", "agent-1"], false)
        .await
        .expect("a replayed put is a no-op");
    assert_eq!(resume_counts(&store).await, (1, 2, 2));
    assert!(
        put_resume(&store, "upd-1", &["agent-1", ""], false)
            .await
            .is_err(),
        "an empty agent id is refused"
    );
    let (agents, kinds_claimable) = store
        .read_sql(|conn| {
            let agents: Vec<String> = list_pending_update_resume_agents(conn, "upd-1")?
                .into_iter()
                .map(|entry| entry.agent_id)
                .collect();
            let kinds: Vec<String> = conn
                .prepare("SELECT DISTINCT kind FROM outbox")?
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            Ok((
                agents,
                kinds
                    .iter()
                    .any(|k| crate::mission::is_agent_outbox_kind(k)),
            ))
        })
        .await
        .expect("pending");
    assert_eq!(agents, ["agent-2", "agent-1"], "listing order is kept");
    assert!(
        !kinds_claimable,
        "the predecessor's agent worker never claims a resume intent"
    );
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resume_list_and_intents_commit_or_roll_back_together() {
    let (dir, store) = resume_store("resume-atomic");
    put_resume(&store, "upd-1", &["agent-1"], true)
        .await
        .expect_err("the enclosing tx rejected");
    assert_eq!(
        resume_counts(&store).await,
        (0, 0, 0),
        "a rejected tx takes the list and its intents with it"
    );
    put_resume(&store, "upd-1", &["agent-1", "agent-poison"], false)
        .await
        .expect_err("an intent write fails");
    assert_eq!(
        resume_counts(&store).await,
        (0, 0, 0),
        "a failed intent leaves no list rows and no intents"
    );
    put_resume(&store, "upd-1", &["agent-1"], false)
        .await
        .expect("retry");
    assert_eq!(resume_counts(&store).await, (1, 1, 1));
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn handoff_import_is_idempotent_and_honors_recorded_resumes() {
    let (dir, store) = resume_store("resume-import");
    let entries = vec![
        UpdateResumeEntry {
            resumed_at_ms: Some(30),
            ..UpdateResumeEntry::for_agent("agent-1")
        },
        UpdateResumeEntry {
            control_channel_uri: Some("unix:///run/host.sock".into()),
            session_bind_token: Some("bind".into()),
            ..UpdateResumeEntry::for_agent("agent-2")
        },
    ];
    for _ in 0..2 {
        let entries = entries.clone();
        let pending = store
            .run(move |writer| {
                writer.internal(move |tx| {
                    Ok(import_update_resume_handoff(
                        tx,
                        "upd-1",
                        &entries,
                        Some(20),
                        25,
                    ))
                })
            })
            .await
            .expect("run")
            .expect("writer")
            .expect("accepted")
            .expect("import");
        assert_eq!(pending, 1);
    }
    let (list, pending) = store
        .read_sql(|conn| {
            Ok((
                get_update_resume_list(conn, "upd-1")?,
                list_pending_update_resume_agents(conn, "upd-1")?,
            ))
        })
        .await
        .expect("read");
    assert_eq!(
        list,
        Some(UpdateResumeList {
            update_id: "upd-1".into(),
            activation_committed_at_ms: Some(20),
            agents: vec![("agent-1".into(), Some(30)), ("agent-2".into(), None)],
        })
    );
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].agent_id, "agent-2");
    assert_eq!(pending[0].session_bind_token.as_deref(), Some("bind"));
    assert_eq!(resume_counts(&store).await, (1, 2, 1));

    let uncommitted = vec![UpdateResumeEntry {
        resumed_at_ms: Some(5),
        ..UpdateResumeEntry::for_agent("agent-3")
    }];
    let refused = store
        .run(move |writer| {
            writer.internal(move |tx| {
                Ok(import_update_resume_handoff(
                    tx,
                    "upd-2",
                    &uncommitted,
                    None,
                    5,
                ))
            })
        })
        .await
        .expect("run")
        .expect("writer")
        .expect("accepted");
    assert!(refused.is_err(), "a resume before commit is refused");
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_forward_migrated_database_fails_closed() {
    let mut conn = wave4_db();
    conn.execute(
        "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, 'x', 'now')",
        params![LATEST_SCHEMA_VERSION + 1],
    )
    .expect("record a future migration");
    let error = migrate(&mut conn).expect_err("newer schema");
    assert!(
        error
            .to_string()
            .contains("newer than this akortd supports"),
        "{error}"
    );
    let mut older = Connection::open_in_memory().expect("open");
    migrate_through(&mut older, 11).expect("an older target on a fresh db");
    migrate(&mut older).expect("then upgrade");
}

#[tokio::test]
async fn snapshot_and_preflight_write_no_boot_rows() {
    let (dir, store) = resume_store("snapshot");
    put_resume(&store, "upd-1", &["agent-1"], false)
        .await
        .expect("put");
    store.shutdown();
    drop(store);
    let db = dir.join(DATABASE_FILE);
    let dest = dir.join("akortd.sqlite3.pre-update");
    let digest = checkpoint_and_snapshot_db(&db, &dest).expect("snapshot");
    assert_eq!(digest, sha256_file_hex(&dest).expect("hash"));
    assert_eq!(
        schema_version(&dest).expect("schema"),
        LATEST_SCHEMA_VERSION as u32
    );
    let copy = Connection::open(&dest).expect("open copy");
    assert_eq!(
        get_update_resume_list(&copy, "upd-1")
            .expect("get")
            .map(|l| l.agents.len()),
        Some(1)
    );

    let report = preflight_state_dir(&dir, Some("env-resume")).expect("preflight");
    assert_eq!(report.environment_id.as_deref(), Some("env-resume"));
    assert!(preflight_state_dir(&dir, Some("env-other")).is_err());

    let fresh = dir.join("fresh");
    let preflight = Store::open_preflight(&fresh, Some("env-new")).expect("preflight fresh");
    drop(preflight);
    let conn = Connection::open(fresh.join(DATABASE_FILE)).expect("open fresh");
    let environments: i64 = conn
        .query_row("SELECT COUNT(*) FROM environment", [], |row| row.get(0))
        .expect("count");
    assert_eq!(environments, 0, "preflight writes no environment row");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn update_resume_list_resumes_each_agent_once_after_activation() {
    let (dir, store) = resume_store("resume-once");
    put_resume(&store, "upd-1", &["agent-2", "agent-1"], false)
        .await
        .expect("put");
    store.shutdown();
    drop(store);
    let conn = Connection::open(dir.join(DATABASE_FILE)).expect("open");
    assert!(
        !mark_update_agent_resumed(&conn, "upd-1", "agent-1", 12).expect("early resume"),
        "nothing resumes before the activation commits"
    );
    assert!(commit_update_activation(&conn, "upd-1", 13).expect("commit"));
    assert!(!commit_update_activation(&conn, "upd-1", 14).expect("replay"));
    assert!(mark_update_agent_resumed(&conn, "upd-1", "agent-1", 15).expect("resume"));
    assert!(!mark_update_agent_resumed(&conn, "upd-1", "agent-1", 16).expect("replay"));
    assert_eq!(
        get_update_resume_list(&conn, "upd-1").expect("get"),
        Some(UpdateResumeList {
            update_id: "upd-1".into(),
            activation_committed_at_ms: Some(13),
            agents: vec![("agent-1".into(), Some(15)), ("agent-2".into(), None)],
        })
    );
    assert_eq!(get_update_resume_list(&conn, "upd-x").expect("get"), None);
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
