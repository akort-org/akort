use super::super::event_usage::LOGGED_BYTES;
use super::savepoints::agent;
use super::*;
use crate::clock::ManualClock;

fn at(hour: u32, minute: u32) -> chrono::DateTime<chrono::Utc> {
    let time = chrono::NaiveDate::from_ymd_opt(2026, 12, 5)
        .and_then(|day| day.and_hms_opt(hour, minute, 0));
    time.expect("valid time").and_utc()
}

/// `(running total, sum over the stored events, their distinct commit times)`.
fn usage(store: &Store) -> (i64, i64, Vec<i64>) {
    store
        .read_sql_blocking(|sql| {
            let total = "SELECT logged_bytes FROM event_log_usage";
            let total = sql.query_row(total, [], |row| row.get(0))?;
            let sum = format!("SELECT COALESCE(SUM({LOGGED_BYTES}), 0) FROM event_log");
            let sum = sql.query_row(&sum, [], |row| row.get(0))?;
            let mut times = sql.prepare(
                "SELECT DISTINCT committed_at_ms FROM event_log ORDER BY committed_at_ms",
            )?;
            let times = times.query_map([], |row| row.get(0))?;
            Ok((total, sum, times.collect::<Result<_, _>>()?))
        })
        .expect("usage")
}

#[tokio::test]
async fn every_flush_dates_its_events_and_adds_their_bytes() {
    let dir = std::env::temp_dir().join(format!("akort-usage-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let clock = Arc::new(ManualClock::new(at(10, 0)));
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-usage"),
            clock: clock.clone(),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");
    assert_eq!(usage(&store), (0, 0, vec![]));
    let envelope = CommandEnvelope {
        method: "SendRequest",
        actor: "owner".into(),
        sender: crate::identity::ActorKind::Owner,
        device: "desktop-local".into(),
        request_id: akort_proto::new_request_id(),
        target: None,
        request: b"usage".to_vec(),
        redacted_request: None,
    };
    let command = store.run(move |w| {
        w.command(&envelope, |tx| {
            tx.put(agent("one"));
            for fails in [false, true] {
                let segment = tx.savepoint(|tx| {
                    tx.put(agent("two"));
                    let flushed = tx.savepoint(|tx| {
                        tx.put(agent("three"));
                        Ok::<_, DaemonError>(())
                    });
                    flushed?.expect("kept");
                    match fails {
                        true => Err(DaemonError::Invalid("undo".into())),
                        false => Ok(()),
                    }
                });
                assert_eq!(segment.expect("usable").is_err(), fails);
            }
            Ok(Accepted::completed(1, None))
        })
    });
    command.await.expect("run").expect("receipt");
    let first = at(10, 0).timestamp_millis();
    let (total, sum, times) = usage(&store);
    assert_eq!((total, times), (sum, vec![first]));
    assert!(total > 0);

    clock.set(at(10, 5));
    let internal = store.run(|w| {
        w.internal(|tx| {
            tx.put(agent("later"));
            Ok(())
        })
    });
    internal.await.expect("run").expect("commit").expect("ok");
    let (after, sum, times) = usage(&store);
    assert_eq!(after, sum);
    assert!(after > total);
    assert_eq!(times, [first, at(10, 5).timestamp_millis()]);

    let lost = store.run(|w| {
        w.conn().execute("DELETE FROM event_log_usage", [])?;
        w.internal(|tx| {
            tx.put(agent("uncounted"));
            Ok(())
        })
    });
    let error = lost.await.expect("run").expect_err("nothing to add to");
    assert!(matches!(error, DaemonError::Corrupt(_)), "{error:?}");
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
