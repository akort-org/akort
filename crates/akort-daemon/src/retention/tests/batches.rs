use super::*;
use crate::transcript::test_support::Rng;

#[tokio::test]
async fn an_event_ages_out_only_past_seven_days() {
    let rig = Rig::open(false);
    rig.say(1..4, 10).await;
    let old_head = rig.daemon.head();
    rig.pass(1_000);
    rig.say(4..6, 10).await;
    let (before, tables) = (rig.log(), rig.other_tables());

    rig.pass(7 * DAY_MS - 1_000);
    let batch = rig.prune(LIMITS.prune).await;
    assert_eq!((batch.aged.rows, batch.more), (0, false), "exactly 7 days");
    assert_eq!(rig.log(), before);
    assert_eq!(rig.bounds().pruned_through, 0);

    rig.pass(1);
    let batch = rig.prune(LIMITS.prune).await;
    let gone: Vec<_> = before.iter().filter(|(c, _)| *c <= old_head).collect();
    assert_eq!(batch.aged.rows, gone.len() as u64);
    assert_eq!(batch.aged.bytes, gone.iter().map(|(_, b)| b).sum::<i64>());
    assert_eq!(batch.oversize.rows, 0);
    assert_eq!(batch.pruned_through, old_head);
    assert_eq!(batch.logged_bytes, rig.logged_bytes());
    assert_eq!(rig.log(), before[gone.len()..]);
    assert_eq!(rig.bounds().pruned_through, old_head);
    assert_eq!(rig.daemon.head(), rig.bounds().head);
    assert_eq!(rig.other_tables(), tables);
}

#[tokio::test]
async fn the_size_cap_deletes_the_oldest_events_beyond_it_and_no_more() {
    let rig = Rig::open(false);
    rig.say(1..9, 100).await;
    let (before, total) = (rig.log(), rig.logged_bytes());
    let cap = |max_logged_bytes| PruneLimits {
        max_logged_bytes,
        ..KEEP
    };
    let batch = rig.prune(cap(total)).await;
    assert_eq!((batch.oversize.rows, batch.more), (0, false), "at the cap");
    let batch = rig.prune(cap(total - 1)).await;
    assert_eq!(
        (batch.oversize.rows, batch.aged.rows),
        (1, 0),
        "one byte over"
    );
    assert_eq!(rig.log(), before[1..]);
    let batch = rig
        .prune(cap(total - before[0].1 - before[1].1 - before[2].1))
        .await;
    assert_eq!(batch.oversize.rows, 2);
    assert_eq!(rig.log(), before[3..]);
    assert_eq!(batch.logged_bytes, rig.logged_bytes());
}

#[tokio::test]
async fn both_limits_apply_to_one_batch_and_the_newest_event_outlives_them() {
    let rig = Rig::open(false);
    rig.say(1..4, 50).await;
    let old = rig.log().len();
    rig.pass(8 * DAY_MS);
    rig.say(4..9, 50).await;
    let before = rig.log();
    let kept: i64 = before[old + 2..].iter().map(|(_, bytes)| bytes).sum();
    let both = PruneLimits {
        max_logged_bytes: kept,
        ..LIMITS.prune
    };
    let batch = rig.prune(both).await;
    assert_eq!((batch.aged.rows, batch.oversize.rows), (old as u64, 2));
    assert_eq!(rig.log(), before[old + 2..]);

    let nothing = PruneLimits {
        max_age_ms: -1,
        max_logged_bytes: 0,
        ..KEEP
    };
    rig.prune(nothing).await;
    let newest = before[before.len() - 1];
    assert_eq!(rig.log(), [newest]);
    assert_eq!(rig.bounds().pruned_through, newest.0 - 1);
    let batch = rig.prune(nothing).await;
    assert_eq!((batch.aged.rows, batch.more), (0, false));
    assert_eq!(rig.log(), [newest]);
    assert_eq!(rig.logged_bytes(), newest.1);
}

#[tokio::test]
async fn a_batch_ends_at_its_rows_or_bytes_and_a_larger_event_goes_alone() {
    let rig = Rig::open(false);
    rig.say(1..7, 100).await;
    rig.say(7..8, 5_000).await;
    rig.say(8..12, 100).await;
    rig.pass(8 * DAY_MS);
    let mut left = rig.log();
    let rows = PruneLimits {
        batch_rows: 2,
        ..LIMITS.prune
    };
    let batch = rig.prune(rows).await;
    assert_eq!((batch.aged.rows, batch.more), (2, true));
    left.drain(..2);
    assert_eq!(rig.log(), left);

    let mut alone = 0;
    let bytes = PruneLimits {
        batch_bytes: left[0].1 + left[1].1,
        ..LIMITS.prune
    };
    loop {
        let batch = rig.prune(bytes).await;
        let fits = batch.aged.bytes <= bytes.batch_bytes;
        assert!(fits || batch.aged.rows == 1, "{batch:?}");
        alone += u32::from(!fits);
        assert!(batch.aged.rows > 0, "every batch makes progress");
        if !batch.more {
            break;
        }
    }
    assert_eq!(alone, 1);
    assert_eq!(rig.log(), left[left.len() - 1..]);
}

#[tokio::test]
async fn events_from_before_the_migration_age_from_it() {
    let rig = Rig::open(false);
    rig.say(1..4, 10).await;
    rig.write_sql("UPDATE event_log SET committed_at_ms = NULL")
        .await;
    let before = rig.log();
    let migrated = rig.daemon.now().timestamp_millis() + DAY_MS;
    rig.host(move |tx| {
        let set = "UPDATE event_log_usage SET legacy_committed_at_ms = ?1";
        tx.sql.execute(set, [migrated]).expect("legacy");
        Ok(())
    })
    .await;
    rig.pass(8 * DAY_MS);
    assert_eq!(rig.prune(LIMITS.prune).await.aged.rows, 0);
    rig.pass(1);
    rig.prune(LIMITS.prune).await;
    assert_eq!(rig.log(), before[before.len() - 1..]);
}

#[tokio::test]
async fn pruning_stops_at_the_first_event_it_keeps_and_leaves_other_streams_alone() {
    let rig = Rig::open(false);
    rig.say(1..8, 10).await;
    let foreign = "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body, committed_at_ms)
                   SELECT environment_id, 'older-epoch', 1, 'older-epoch:1', 'agents', 'a', x'00', 0 FROM environment;
                   UPDATE event_log_usage SET logged_bytes = logged_bytes + 1;";
    rig.write_sql(foreign).await;
    let before = rig.log();
    rig.pass(8 * DAY_MS);
    let (recent, now) = (before[4].0, rig.daemon.now().timestamp_millis());
    rig.host(move |tx| {
        let set = "UPDATE event_log SET committed_at_ms = ?1 WHERE cursor = ?2 AND stream_epoch <> 'older-epoch'";
        tx.sql
            .execute(set, [now, recent as i64])
            .expect("a recent event among old ones");
        Ok(())
    })
    .await;
    let batch = rig.prune(LIMITS.prune).await;
    assert_eq!((batch.aged.rows, batch.more), (4, false));
    assert_eq!(rig.log(), before[4..]);
    rig.prune(PruneLimits {
        max_logged_bytes: 0,
        ..KEEP
    })
    .await;
    assert_eq!(rig.log().len(), 1);
    let older = rig.sql(|sql| {
        let count = "SELECT COUNT(*) FROM event_log WHERE stream_epoch = 'older-epoch'";
        Ok(sql.query_row(count, [], |row| row.get::<_, i64>(0))?)
    });
    assert_eq!(older, 1);
    rig.logged_bytes();
}

#[tokio::test]
async fn a_failed_batch_changes_nothing() {
    let rig = Rig::open(false);
    rig.say(1..8, 10).await;
    rig.pass(8 * DAY_MS);
    rig.write_sql(
        "CREATE TRIGGER refuse_floor BEFORE INSERT ON event_log_floor BEGIN SELECT RAISE(ABORT, 'floor'); END",
    )
    .await;
    let (before, bytes) = (rig.log(), rig.logged_bytes());
    let error = rig.try_prune(LIMITS.prune).await.expect_err("refused");
    assert!(error.to_string().contains("floor"), "{error}");
    assert_eq!((rig.log(), rig.logged_bytes()), (before.clone(), bytes));
    assert_eq!(rig.bounds().pruned_through, 0);
    let refused = Pruned {
        failed: true,
        ..Default::default()
    };
    assert_eq!(rig.prune_pass(limits(LIMITS.prune)).await, refused);
    rig.write_sql("DROP TRIGGER refuse_floor").await;
    let pruned = rig.prune_pass(limits(LIMITS.prune)).await;
    assert_eq!(pruned.aged.rows, before.len() as u64 - 1);
}

#[tokio::test]
async fn a_log_emptied_through_its_head_keeps_the_head_over_a_restart() {
    let mut rig = Rig::open(false);
    rig.say(1..8, 10).await;
    let head = rig.daemon.head();
    rig.prune_through(head - 1).await;
    rig.write_sql(
        "UPDATE event_log_floor SET pruned_through = (SELECT MAX(cursor) FROM event_log);
         DELETE FROM event_log; UPDATE event_log_usage SET logged_bytes = 0;",
    )
    .await;
    rig.reopen();
    let bounds = rig.bounds();
    assert!(bounds.head >= head && rig.daemon.head() == bounds.head);
    let next = rig.daemon.head() + 1;
    rig.say(20..21, 10).await;
    assert_eq!(rig.cursors().last(), Some(&next));
    assert_eq!(rig.daemon.head(), next);
}

#[tokio::test]
async fn random_appends_rollbacks_prunes_and_restarts_keep_the_accounts() {
    let mut rig = Rig::open(false);
    let mut rng = Rng(0xD6);
    let (mut ordinal, mut floor) = (1, 0);
    let mut pruned_rows = 0;
    for _ in 0..120 {
        let (expected, head) = (rig.log(), rig.daemon.head());
        match rng.below(5) {
            0 | 1 => {
                let (count, bytes) = (1 + rng.below(6), rng.below(400) as usize);
                rig.say(ordinal..ordinal + count, bytes).await;
                ordinal += count;
            }
            2 => {
                let (first, fails) = (ordinal, rng.below(2) == 0);
                ordinal += 3;
                rig.host(move |tx| {
                    tx.put(row(&format!("row-{first:06}"), first, "kept"));
                    let undone = tx.savepoint(|tx| {
                        tx.put(row(&format!("row-{:06}", first + 1), first + 1, "maybe"));
                        match fails {
                            true => Err(DaemonError::Invalid("undo".into())),
                            false => Ok(()),
                        }
                    });
                    assert_eq!(undone.expect("usable").is_err(), fails);
                    tx.put(row(&format!("row-{:06}", first + 2), first + 2, "after"));
                    Ok(())
                })
                .await;
            }
            3 => {
                let tables = rig.other_tables();
                let limits = PruneLimits {
                    max_age_ms: rng.below(3_000) as i64,
                    max_logged_bytes: rng.below(8_000) as i64,
                    batch_rows: 1 + rng.below(12),
                    batch_bytes: 1 + rng.below(2_000) as i64,
                };
                let batch = rig.prune(limits).await;
                let rows = (batch.aged.rows + batch.oversize.rows) as usize;
                pruned_rows += rows;
                assert_eq!(rig.log(), expected[rows..], "only a prefix goes");
                assert_eq!(rig.other_tables(), tables);
                assert_eq!((rig.daemon.head(), rig.bounds().head), (head, head));
                assert_eq!(batch.pruned_through, rig.bounds().pruned_through);
                assert!(rows == 0 || batch.pruned_through == expected[rows - 1].0);
            }
            _ => {
                rig.pass(rng.below(2_000) as i64);
                if rng.below(4) == 0 {
                    rig.reopen();
                }
            }
        }
        rig.logged_bytes();
        let bounds = rig.bounds();
        assert!(bounds.pruned_through >= floor, "the watermark never falls");
        assert_eq!(bounds.head, rig.daemon.head());
        assert!(rig.cursors().iter().all(|c| *c > bounds.pruned_through));
        floor = bounds.pruned_through;
    }
    assert!(pruned_rows > 50, "{pruned_rows}");
}
