//! How a transcript row's immediate SQL write behaves on every way a transaction can end.

use prost::Message;

use super::savepoints::{agent, savepoint_store};
use super::*;
use crate::transcript::Transcripts;
use crate::transcript::test_support::{recounted, row};

/// Refuses rows named `bad*`, ends the whole SQL transaction for `end*`.
const TRIGGERS: &str = "
    CREATE TRIGGER refuse_row BEFORE INSERT ON transcript_items WHEN NEW.id LIKE 'bad%'
    BEGIN SELECT RAISE(ABORT, 'row refused'); END;
    CREATE TRIGGER end_tx BEFORE INSERT ON transcript_items WHEN NEW.id LIKE 'end%'
    BEGIN SELECT RAISE(ROLLBACK, 'tx ended'); END;";

struct Rig {
    dir: PathBuf,
    store: Store,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.store.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn rig(name: &str) -> Rig {
    let (dir, store) = savepoint_store(name);
    store
        .run(|w| w.conn().execute_batch(TRIGGERS))
        .await
        .expect("run")
        .expect("triggers");
    Rig { dir, store }
}

type Outcome = Result<Result<(), crate::error::Rejection>, DaemonError>;

impl Rig {
    async fn internal(
        &self,
        decide: impl FnOnce(&mut Tx) -> Result<(), crate::error::Rejection> + Send + 'static,
    ) -> Outcome {
        self.store.run(|w| w.internal(decide)).await.expect("run")
    }

    async fn command(
        &self,
        decide: impl FnOnce(&mut Tx) -> Decision + Send + 'static,
    ) -> Result<v1::Receipt, DaemonError> {
        let envelope = CommandEnvelope {
            method: "SendRequest",
            actor: "owner".into(),
            sender: crate::identity::ActorKind::Owner,
            device: "desktop-local".into(),
            request_id: akort_proto::new_request_id(),
            target: None,
            request: b"rows".to_vec(),
            redacted_request: None,
        };
        let run = self.store.run(move |w| w.command(&envelope, decide));
        run.await.expect("run")
    }

    /// Ids and cursors of the committed rows, each checked against its body.
    fn rows(&self) -> Vec<(String, i64)> {
        self.store
            .read_sql_blocking(|sql| Ok(recounted(sql).0))
            .expect("rows")
            .into_iter()
            .map(|row| (row.0, row.6))
            .collect()
    }

    fn ids(&self) -> Vec<String> {
        self.rows().into_iter().map(|(id, _)| id).collect()
    }

    fn count(&self, statement: &'static str) -> i64 {
        self.store
            .read_sql_blocking(|sql| Ok(sql.query_row(statement, [], |row| row.get(0))?))
            .expect("count")
    }
}

#[tokio::test]
async fn a_row_carries_the_cursor_of_its_own_event() {
    let rig = rig("row-cursors").await;
    rig.command(|tx| {
        tx.put(agent("first"));
        tx.put(row("one", "t", 1));
        let kept = tx.savepoint(|tx| {
            tx.put(row("two", "t", 2));
            tx.put(agent("second"));
            tx.put(row("one", "t", 3));
            Ok::<_, DaemonError>(())
        });
        kept.expect("usable").expect("kept");
        let undone = tx.savepoint(|tx| {
            tx.put(row("gone", "t", 9));
            Err::<(), _>(DaemonError::Invalid("undo".into()))
        });
        assert!(undone.expect("usable").is_err());
        tx.put(row("three", "t", 4));
        Ok(Accepted::completed(1, None))
    })
    .await
    .expect("receipt");
    let logged: Vec<(String, i64)> = rig
        .store
        .read_sql_blocking(|sql| {
            let mut stmt = sql.prepare(
                "SELECT aggregate_id, MAX(cursor) FROM event_log WHERE aggregate_kind = 'transcript'
                 GROUP BY aggregate_id ORDER BY aggregate_id",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .expect("events");
    assert_eq!(rig.rows(), logged);
    assert_eq!(logged.len(), 3);
}

#[tokio::test]
async fn a_failed_row_undoes_its_own_savepoint_and_leaves_the_siblings() {
    let rig = rig("row-siblings").await;
    let decided = rig.internal(|tx| {
        let put = |tx: &mut Tx, id: &'static str| {
            tx.savepoint(|tx| {
                tx.put(row(id, "t", 1));
                tx.put(agent(id));
                Ok::<_, DaemonError>(())
            })
            .expect("usable")
        };
        assert!(put(tx, "before").is_ok());
        let error = put(tx, "bad").expect_err("an ignored failure still undoes the segment");
        assert!(matches!(error, DaemonError::Sqlite(_)), "{error:?}");
        assert!(error.to_string().contains("row refused"), "{error}");
        assert!(tx.get::<v1::Agent>("bad").is_none());
        assert!(put(tx, "after").is_ok());
        tx.put(row("late", "t", 2));
        Ok(())
    });
    decided.await.expect("commit").expect("accepted");
    assert_eq!(rig.ids(), ["after", "before", "late"]);
    let agents = rig.count("SELECT COUNT(*) FROM entities WHERE kind = 'agents'");
    assert_eq!(agents, 2);
}

#[tokio::test]
async fn an_inner_failure_leaves_the_outer_savepoint_usable() {
    let rig = rig("row-nested").await;
    let decided = rig.internal(|tx| {
        let outer = tx.savepoint(|tx| {
            tx.put(row("outer", "t", 1));
            let inner = tx.savepoint(|tx| {
                tx.put(row("inner", "t", 2));
                tx.remove::<v1::TranscriptItem>("outer");
                tx.put(row("bad", "t", 3));
                Ok::<_, DaemonError>(())
            })?;
            assert!(inner.is_err());
            assert_eq!(tx.transcripts().max_ordinal("t")?, 1);
            tx.put(row("resumed", "t", 2));
            Ok::<_, DaemonError>(())
        });
        outer.expect("usable").expect("the outer one continues");
        Ok(())
    });
    decided.await.expect("commit").expect("accepted");
    assert_eq!(rig.ids(), ["outer", "resumed"]);
}

#[tokio::test]
async fn a_failure_before_a_savepoint_is_never_cleared_by_it() {
    let rig = rig("row-before").await;
    let refused = rig.internal(|tx| {
        tx.put(row("bad", "t", 1));
        let opened = tx.savepoint(|tx| {
            tx.put(row("inside", "t", 2));
            Ok::<_, DaemonError>(())
        });
        assert!(opened.is_err(), "it fails like a failed flush at its entry");
        tx.put(row("later", "t", 3));
        Ok(())
    });
    let error = refused.await.expect_err("aborted").to_string();
    assert!(error.contains("row refused"), "{error}");
    assert!(rig.ids().is_empty());
}

#[tokio::test]
async fn an_ignored_failure_outside_a_savepoint_aborts_the_transaction() {
    let rig = rig("row-top").await;
    let (head, events) = (rig.store.head(), "SELECT COUNT(*) FROM event_log");
    let refused = rig.internal(|tx| {
        tx.put(agent("alongside"));
        tx.put(row("bad", "t", 1));
        assert!(tx.remove::<v1::TranscriptItem>("alongside").is_none());
        Ok(())
    });
    let error = refused.await.expect_err("aborted");
    assert!(matches!(error, DaemonError::Sqlite(_)), "{error:?}");
    let refused = rig.command(|tx| {
        tx.put(row("good", "t", 1));
        tx.put(row("bad", "t", 2));
        Ok(Accepted::completed(1, None))
    });
    assert!(refused.await.is_err());
    assert!(rig.ids().is_empty());
    assert_eq!((rig.store.head(), rig.count(events)), (head, 0));
    assert!(rig.store.state.read().tables.agents.is_empty());
}

#[tokio::test]
async fn a_write_that_ends_the_sql_transaction_leaves_nothing_behind() {
    const RAW: &str = "INSERT INTO meta (key, value) VALUES ('raw' || random(), '1')";
    let rig = rig("row-ended").await;
    let refused = rig.internal(|tx| {
        tx.put(row("good", "t", 1));
        tx.put(row("end", "t", 2));
        tx.sql.execute(RAW, []).expect("a later raw write");
        assert!(!tx.sql.is_autocommit());
        Ok(())
    });
    assert!(refused.await.is_err());
    let refused = rig.command(|tx| {
        let ended = tx.savepoint(|tx| {
            tx.put(row("end", "t", 2));
            tx.sql.execute(RAW, [])?;
            Ok::<_, DaemonError>(())
        });
        assert!(ended.is_err(), "the enclosing transaction is gone");
        tx.sql.execute(RAW, []).expect("a later raw write");
        Ok(Accepted::completed(1, None))
    });
    assert!(refused.await.is_err());
    assert!(rig.ids().is_empty());
    let left = "SELECT (SELECT COUNT(*) FROM meta WHERE key LIKE 'raw%')
                     + (SELECT COUNT(*) FROM event_log) + (SELECT COUNT(*) FROM receipts)";
    assert_eq!(rig.count(left), 0);
    let recovered = rig.internal(|tx| {
        tx.put(row("next", "t", 1));
        Ok(())
    });
    recovered.await.expect("commit").expect("accepted");
    assert_eq!(rig.ids(), ["next"]);
}

#[tokio::test]
async fn rejections_and_failed_commits_keep_the_committed_rows() {
    let rig = rig("row-exits").await;
    let seeded = rig.internal(|tx| {
        tx.put(row("kept", "t", 1));
        Ok(())
    });
    seeded.await.expect("commit").expect("accepted");
    let before = rig.rows();
    let touch = |tx: &mut Tx| {
        tx.put(row("kept", "u", 7));
        tx.put(row("new", "t", 2));
        tx.remove::<v1::TranscriptItem>("kept").expect("own row");
        assert!(!tx.transcripts().contains("kept").expect("row"));
    };

    let rejected = rig.command(move |tx| {
        touch(tx);
        Err(crate::error::invalid())
    });
    let receipt = rejected.await.expect("a rejection still commits a receipt");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(rig.rows(), before);

    let rejected = rig.internal(move |tx| {
        touch(tx);
        Err(crate::error::invalid())
    });
    assert!(rejected.await.expect("run").is_err());
    assert_eq!(rig.rows(), before);

    // A deferred foreign key fails the COMMIT itself, after every row was written.
    let uncommitted = rig.internal(move |tx| {
        touch(tx);
        tx.sql
            .execute(
                "INSERT INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor)
                 VALUES ('orphan', 'o', 'x', 0, 0, 1)",
                [],
            )
            .expect("deferred until the commit");
        Ok(())
    });
    let error = uncommitted.await.expect_err("commit refused").to_string();
    assert!(error.contains("FOREIGN KEY"), "{error}");
    assert_eq!(rig.rows(), before);
    let live = rig.store.read_sql_blocking(|sql| {
        let transcripts = Transcripts::new(sql);
        Ok((transcripts.contains("new")?, transcripts.max_ordinal("t")?))
    });
    assert_eq!(live.expect("rows"), (false, 1));
}

#[tokio::test]
async fn a_transcript_row_left_in_entities_fails_the_boot() {
    let rig = rig("row-stray").await;
    rig.store.shutdown();
    let sql = Connection::open(&rig.store.path).expect("open");
    sql.execute(
        "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('transcript', 'stray', ?1, 1)",
        [row("stray", "t", 1).encode_to_vec()],
    )
    .expect("stray row");
    let error = Store::open_preflight(&rig.dir, None)
        .err()
        .expect("refused")
        .to_string();
    assert!(error.contains("unknown entity kind transcript"), "{error}");
    let kept: i64 = sql
        .query_row(
            "SELECT COUNT(*) FROM entities WHERE kind = 'transcript'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(kept, 1, "the row is still there to repair");
}
