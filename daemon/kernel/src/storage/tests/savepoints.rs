use super::*;

pub(super) fn savepoint_store(name: &str) -> (std::path::PathBuf, Store) {
    savepoint_store_with(name, "env-savepoint", Default::default())
}

pub(super) fn savepoint_store_with(
    name: &str,
    env: &str,
    mesh: crate::mesh::MeshRuntime,
) -> (std::path::PathBuf, Store) {
    let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some(env),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh,
        },
        |writer| {
            writer.conn.execute_batch(
                "CREATE TRIGGER refuse_bad BEFORE INSERT ON entities WHEN NEW.id LIKE 'bad%' BEGIN SELECT RAISE(ABORT, 'bad'); END;
                 CREATE TRIGGER refuse_bad_event BEFORE INSERT ON event_log WHEN NEW.aggregate_id = 'bad-event' BEGIN SELECT RAISE(ABORT, 'bad'); END;
                 CREATE TRIGGER refuse_snapshot_insert BEFORE INSERT ON state_snapshots WHEN NEW.key LIKE '%snapfail%' BEGIN SELECT RAISE(ABORT, 'snap'); END;
                 CREATE TRIGGER refuse_snapshot_update BEFORE UPDATE ON state_snapshots WHEN NEW.key LIKE '%snapfail%' BEGIN SELECT RAISE(ABORT, 'snap'); END;
                 CREATE TRIGGER rollback_all BEFORE INSERT ON entities WHEN NEW.id = 'rollback-all' BEGIN SELECT RAISE(ROLLBACK, 'gone'); END;",
            )?;
            Ok(())
        },
    )
    .expect("open store");
    (dir, store)
}

pub(super) fn agent(id: &str) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".into(),
            id: id.into(),
            revision: 1,
            environment_id: "env-savepoint".into(),
        }),
        ..Default::default()
    }
}

/// Committed agent ids, logged events and the internal sequence, as stored.
pub(super) async fn savepoint_outcome(store: &Store) -> (Vec<String>, i64, u64) {
    let sequence = store.state.read().internal.sequence;
    let (ids, events) = store
        .read_sql(|conn| {
            let mut stmt =
                conn.prepare("SELECT id FROM entities WHERE kind = 'agents' ORDER BY id")?;
            let ids = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let events: i64 =
                conn.query_row("SELECT COUNT(*) FROM event_log", [], |row| row.get(0))?;
            Ok((ids, events))
        })
        .await
        .expect("read");
    (ids, events, sequence)
}

async fn receipt_row(store: &Store, id: &str) -> (i64, Vec<u8>) {
    let id = id.to_owned();
    store
        .read_sql(move |conn| {
            Ok(conn.query_row(
                "SELECT committed_cursor, receipt FROM receipts WHERE client_request_id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .expect("receipt row")
}

async fn woke(notify: &Notify) -> bool {
    tokio::time::timeout(std::time::Duration::ZERO, notify.notified())
        .await
        .is_ok()
}

#[tokio::test]
async fn wake_outbox_notifies_only_after_a_commit() {
    let notify = Arc::new(Notify::new());
    let dir = std::env::temp_dir().join(format!("akort-wake-outbox-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-wake"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: notify.clone(),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");
    let envelope = |label: &str| CommandEnvelope {
        method: "SendRequest",
        actor: "owner".into(),
        sender: crate::identity::ActorKind::Owner,
        device: "desktop-local".into(),
        request_id: akort_proto::new_request_id(),
        target: None,
        request: label.as_bytes().to_vec(),
        redacted_request: None,
    };
    let rejected = envelope("rejected");
    store
        .run(move |w| {
            w.command(&rejected, |tx| {
                tx.wake_outbox();
                Err(crate::error::invalid())
            })
        })
        .await
        .expect("run")
        .expect("receipt");
    assert!(!woke(&notify).await, "a rejected decision wakes nothing");

    store
        .run(|w| {
            w.internal(|tx| {
                let refused = tx
                    .savepoint(|tx| {
                        tx.wake_outbox();
                        Err::<(), _>(DaemonError::Invalid("refused".into()))
                    })
                    .expect("savepoint usable");
                assert!(refused.is_err());
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert!(
        !woke(&notify).await,
        "a rolled-back savepoint wakes nothing"
    );

    store
        .run(|w| {
            w.internal(|tx| {
                tx.savepoint(|tx| {
                    tx.wake_outbox();
                    Ok::<_, DaemonError>(())
                })
                .expect("savepoint usable")
                .expect("kept");
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert!(
        woke(&notify).await,
        "a committed savepoint wakes the worker"
    );

    store
        .run(|w| {
            w.internal(|tx| {
                tx.wake_outbox();
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert!(woke(&notify).await, "a committed tx wakes the worker");

    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn failed_savepoint_undoes_only_its_own_sql_memory_and_events() {
    let (dir, store) = savepoint_store("savepoint-fail");
    let envelope = CommandEnvelope {
        method: "SendRequest",
        actor: "agent-1".into(),
        sender: crate::identity::Actor::agent("token", "agent-1", "coordinator", "m1", 1, 1).kind,
        device: "agent:agent-1".into(),
        request_id: akort_proto::new_request_id(),
        target: None,
        request: b"settled-later".to_vec(),
        redacted_request: None,
    };
    let receipt_id = envelope.request_id.clone();
    store
        .run(move |w| w.command(&envelope, |_| Ok(Accepted::completed(1, None))))
        .await
        .expect("run")
        .expect("receipt");
    let receipt_before = receipt_row(&store, &receipt_id).await;
    let settled_id = receipt_id.clone();
    let mut live = store.events.subscribe();
    let head_before = store.head();
    let (_, events_before, sequence_before) = savepoint_outcome(&store).await;
    let failures = store
        .run(move |w| {
            w.internal(|tx| {
                tx.put(agent("early"));
                let kept = tx
                    .savepoint(|tx| {
                        tx.put(agent("kept"));
                        tx.next_id("kept");
                        Ok::<_, DaemonError>(())
                    })
                    .expect("savepoint usable");
                let flushed = tx
                    .savepoint(|tx| {
                        tx.next_id("bad");
                        tx.emit(Change::Invalidated(v1::Ref::default()));
                        tx.settle_receipt(
                            "agent-1",
                            "agent:agent-1",
                            v1::Receipt {
                                client_request_id: settled_id,
                                revision: 99,
                                ..Default::default()
                            },
                        );
                        tx.put(agent("bad-row"));
                        Ok::<_, DaemonError>(())
                    })
                    .expect("savepoint usable");
                let event_refused = tx
                    .savepoint(|tx| {
                        tx.put(agent("event-row"));
                        tx.emit(Change::Invalidated(v1::Ref {
                            kind: "agents".into(),
                            id: "bad-event".into(),
                            ..Default::default()
                        }));
                        Ok::<_, DaemonError>(())
                    })
                    .expect("savepoint usable");
                let refused = tx
                    .savepoint(|tx| {
                        tx.put(agent("refused"));
                        tx.next_id("refused");
                        tx.enqueue("refused", "send", ("agents", "refused"), Vec::new());
                        Err::<(), _>(DaemonError::Invalid("refused".into()))
                    })
                    .expect("savepoint usable");
                assert!(tx.get::<v1::Agent>("bad-row").is_none());
                assert!(tx.get::<v1::Agent>("refused").is_none());
                assert!(tx.get::<v1::Agent>("event-row").is_none());
                tx.put(agent("late"));
                Ok([
                    kept.is_err(),
                    flushed.is_err(),
                    event_refused.is_err(),
                    refused.is_err(),
                ])
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert_eq!(
        failures,
        [false, true, true, true],
        "a row or event refused at flush fails its own savepoint"
    );
    assert_eq!(
        receipt_row(&store, &receipt_id).await,
        receipt_before,
        "the failed savepoint's receipt settle rolled back"
    );
    let batch = live.try_recv().expect("one published batch");
    let cursors: Vec<u64> = batch.events.iter().map(|(cursor, ..)| *cursor).collect();
    assert_eq!(
        cursors,
        (head_before + 1..=head_before + 3).collect::<Vec<_>>(),
        "published cursors are contiguous across savepoints"
    );
    assert_eq!(
        (batch.head, store.head()),
        (head_before + 3, head_before + 3)
    );
    assert!(live.try_recv().is_err(), "published once, after the commit");

    let (ids, events, sequence) = savepoint_outcome(&store).await;
    assert_eq!(ids, ["early", "kept", "late"]);
    let logged: Vec<i64> = store
        .read_sql(move |conn| {
            let mut stmt =
                conn.prepare("SELECT cursor FROM event_log WHERE cursor > ?1 ORDER BY cursor")?;
            let rows = stmt
                .query_map(params![head_before as i64], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("cursors");
    assert_eq!(
        logged,
        cursors.iter().map(|c| *c as i64).collect::<Vec<_>>()
    );
    assert_eq!(
        events - events_before,
        3,
        "the failed savepoints' events never log"
    );
    assert_eq!(
        sequence,
        sequence_before + 1,
        "only the kept savepoint's internal change survives"
    );
    assert!(store.state.read().tables.agents.contains_key("kept"));
    let outbox: i64 = store
        .read_sql(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?))
        .await
        .expect("outbox");
    assert_eq!(outbox, 0);
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn nested_savepoints_roll_back_innermost_first_and_with_their_parent() {
    let (dir, store) = savepoint_store("savepoint-nested");
    let (_, events_before, sequence_before) = savepoint_outcome(&store).await;
    store
        .run(|w| {
            w.internal(|tx| {
                let parent = tx
                    .savepoint(|tx| {
                        tx.put(agent("parent"));
                        let child = tx
                            .savepoint(|tx| {
                                tx.next_id("child");
                                tx.put(agent("bad-child"));
                                Ok::<_, DaemonError>(())
                            })
                            .expect("usable");
                        assert!(child.is_err());
                        tx.next_id("parent");
                        Ok::<_, DaemonError>(())
                    })
                    .expect("usable");
                assert!(parent.is_ok());
                let doomed = tx
                    .savepoint(|tx| {
                        tx.savepoint(|tx| {
                            tx.put(agent("child-of-doomed"));
                            tx.next_id("child");
                            Ok::<_, DaemonError>(())
                        })?
                        .expect("inner commits");
                        Err::<(), _>(DaemonError::Invalid("doomed".into()))
                    })
                    .expect("usable");
                assert!(doomed.is_err());
                assert!(tx.get::<v1::Agent>("child-of-doomed").is_none());
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");

    let (ids, events, sequence) = savepoint_outcome(&store).await;
    assert_eq!(ids, ["parent"]);
    assert_eq!(events - events_before, 1);
    assert_eq!(sequence, sequence_before + 1);
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

pub(super) fn transcript_with_attachments(id: &str, count: usize) -> v1::TranscriptItem {
    let attachments = (0..count)
        .map(|i| v1::Attachment {
            id: format!("{id}-a{i}"),
            media_type: "image/png".into(),
            byte_size: 1,
            sha256: "0".repeat(64),
            name: "shot.png".into(),
            artifact: Some(v1::Ref {
                kind: "artifact".into(),
                id: format!("art-{i}"),
                ..Default::default()
            }),
            ..Default::default()
        })
        .collect();
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: id.into(),
            revision: 1,
            environment_id: "env-savepoint".into(),
        }),
        thread_id: "thread".into(),
        ordinal: 1,
        attachments,
        ..Default::default()
    }
}

#[tokio::test]
async fn transcript_items_over_the_attachment_caps_never_commit_or_stream() {
    let (dir, store) = savepoint_store("attachment-caps");
    let mut live = store.events.subscribe();
    let head_before = store.head();
    let within = store
        .run(|w| {
            w.internal(|tx| {
                tx.put(transcript_with_attachments(
                    "ok",
                    akort_proto::MAX_ATTACHMENTS_PER_ITEM,
                ));
                Ok(())
            })
        })
        .await
        .expect("run");
    assert!(within.is_ok(), "{within:?}");
    assert!(live.try_recv().is_ok(), "an admitted item streams");
    let head_after_ok = store.head();
    assert!(head_after_ok > head_before);

    let mut oversized = transcript_with_attachments("big", 1);
    oversized.attachments[0].name = "n".repeat(akort_proto::MAX_ATTACHMENT_METADATA_BYTES);
    for item in [
        transcript_with_attachments("many", akort_proto::MAX_ATTACHMENTS_PER_ITEM + 1),
        oversized,
    ] {
        let id = crate::state::ref_id(&item.r#ref);
        let refused = store
            .run(move |w| {
                w.internal(move |tx| {
                    tx.put(agent("alongside"));
                    tx.put(item);
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(refused.is_err(), "{id} must abort the tx");
        assert_eq!(store.head(), head_after_ok, "{id} commits nothing");
        assert!(live.try_recv().is_err(), "{id} never reaches SyncEvents");
        let stored =
            store.read_sql_blocking(|sql| crate::transcript::Transcripts::new(sql).contains(&id));
        assert!(!stored.expect("rows"));
        assert!(!store.state.read().tables.agents.contains_key("alongside"));
    }
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_fatal_savepoint_error_aborts_the_tx_even_if_ignored() {
    let (dir, store) = savepoint_store("savepoint-fatal");
    let head_before = store.head();
    let aborted = store
        .run(|w| {
            w.internal(|tx| {
                tx.put(agent("before-fatal"));
                let broken = tx.savepoint(|tx| {
                    tx.sql.execute_batch("RELEASE tx_segment")?;
                    Err::<(), _>(DaemonError::Invalid("then fails".into()))
                });
                assert!(broken.is_err(), "ROLLBACK TO a released savepoint fails");
                tx.put(agent("after-fatal"));
                Ok(())
            })
        })
        .await
        .expect("run");
    assert!(aborted.is_err(), "the writer refuses to commit");
    let (ids, ..) = savepoint_outcome(&store).await;
    assert!(ids.is_empty());
    assert_eq!(store.head(), head_before);
    assert!(store.state.read().tables.agents.is_empty(), "memory undone");
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rolled_back_savepoints_never_publish_their_flushed_events() {
    let (dir, store) = savepoint_store("savepoint-publish");
    let mut live = store.events.subscribe();
    let head_before = store.head();
    let outcomes = store
        .run(|w| {
            w.internal(|tx| {
                tx.put(agent("early"));
                let snapshot = tx
                    .savepoint(|tx| {
                        tx.put(agent("snapshot-row"));
                        tx.internal()
                            .agents
                            .insert("snapfail".into(), Default::default());
                        Ok::<_, DaemonError>(())
                    })
                    .expect("usable");
                let parent = tx
                    .savepoint(|tx| {
                        tx.savepoint(|tx| {
                            tx.put(agent("released-child"));
                            tx.enqueue("child", "send", ("agents", "child"), Vec::new());
                            Ok::<_, DaemonError>(())
                        })?
                        .expect("child released");
                        Err::<(), _>(DaemonError::Invalid("parent fails".into()))
                    })
                    .expect("usable");
                tx.put(agent("late"));
                Ok((snapshot.is_err(), parent.is_err()))
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert_eq!(outcomes, (true, true));

    let batch = live.try_recv().expect("one published batch");
    let published: Vec<i64> = batch.events.iter().map(|(c, ..)| *c as i64).collect();
    let logged: Vec<i64> = store
        .read_sql(move |conn| {
            let mut stmt =
                conn.prepare("SELECT cursor FROM event_log WHERE cursor > ?1 ORDER BY cursor")?;
            let rows = stmt
                .query_map(params![head_before as i64], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("cursors");
    let contiguous: Vec<i64> = (head_before as i64 + 1..=head_before as i64 + 2).collect();
    assert_eq!(published, contiguous, "only early and late publish");
    assert_eq!(logged, contiguous);
    assert_eq!(store.head(), head_before + 2);
    let (ids, ..) = savepoint_outcome(&store).await;
    assert_eq!(ids, ["early", "late"]);
    assert!(!store.state.read().internal.agents.contains_key("snapfail"));

    // The same insert under a name the triggers let through.
    let kept = store.run(|w| {
        w.internal(|tx| {
            tx.internal()
                .agents
                .insert("snapkept".into(), Default::default());
            Ok(())
        })
    });
    kept.await.expect("run").expect("commit").expect("decided");
    let stored: Vec<(String, String, i64)> = store
        .read_sql(|conn| {
            let read = "SELECT key, typeof(body), codec FROM state_snapshots ORDER BY key";
            let mut stmt = conn.prepare(read)?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
        .expect("snapshot");
    let text = |key: &str| (key.to_owned(), "text".to_owned(), 0);
    assert_eq!(stored, [text("agents/snapkept"), text("scalars")]);
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn no_savepoint_writes_after_a_fatal_one_even_if_ignored() {
    let (dir, store) = savepoint_store("savepoint-fatal-next");
    let head_before = store.head();
    let aborted = store
        .run(|w| {
            w.internal(|tx| {
                let fatal = tx.savepoint(|tx| {
                    tx.put(agent("rollback-all"));
                    Ok::<_, DaemonError>(())
                });
                assert!(fatal.is_err(), "RAISE(ROLLBACK) ended the whole SQL tx");
                let next = tx.savepoint(|tx| {
                    tx.put(agent("after-fatal"));
                    Ok::<_, DaemonError>(())
                });
                assert!(next.is_err(), "refused before writing anything");
                Ok(())
            })
        })
        .await
        .expect("run");
    assert!(aborted.is_err(), "the writer refuses to commit");
    let (ids, ..) = savepoint_outcome(&store).await;
    assert!(ids.is_empty(), "nothing autocommitted: {ids:?}");
    assert_eq!(store.head(), head_before);
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_parent_never_flushes_after_an_ignored_fatal_child() {
    let (dir, store) = savepoint_store("savepoint-fatal-nested");
    let head_before = store.head();
    let aborted = store
        .run(|w| {
            w.internal(|tx| {
                let parent = tx.savepoint(|tx| {
                    let child = tx.savepoint(|tx| {
                        tx.put(agent("rollback-all"));
                        Ok::<_, DaemonError>(())
                    });
                    assert!(child.is_err(), "RAISE(ROLLBACK) ended the whole SQL tx");
                    tx.put(agent("parent-after-fatal"));
                    Ok::<_, DaemonError>(())
                });
                assert!(parent.is_err(), "the parent's post-body flush is refused");
                Ok(())
            })
        })
        .await
        .expect("run");
    assert!(aborted.is_err(), "the writer refuses to commit");
    let (ids, ..) = savepoint_outcome(&store).await;
    assert!(ids.is_empty(), "nothing autocommitted: {ids:?}");
    assert_eq!(store.head(), head_before);
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
