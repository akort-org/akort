//! The eviction floor: when it moves, and that nothing else changes it.

use akort_proto::MAX_ACTIVITY_ROWS;

use super::*;
use crate::activity::row::cursor_of;
use crate::event_scope::ACTIVITY_FLOOR_KEY;

async fn record_in_new_projects(host: &Host, from: usize, count: usize) {
    host.write(move |tx| {
        for n in from..from + count {
            tx.record_activity(ActivityDraft {
                project_id: Some(format!("project-{n}")),
                ..ActivityDraft::new(ActivityKind::AgentFailed, ActivitySeverity::Error)
            });
        }
    })
    .await;
}

#[tokio::test]
async fn the_floor_moves_only_with_an_eviction_and_outlives_everything_else() {
    let host = Host::open();
    for batch in 0..20 {
        record_in_new_projects(&host, batch * 50, 50).await;
    }
    let rows = host.rows();
    assert_eq!((rows.len(), host.floor()), (MAX_ACTIVITY_ROWS, 0));
    assert!(rows.iter().all(|row| row.evicted_through == 0));
    let oldest = rows[0].key();
    assert_eq!(oldest.len(), 53, "20 digits, a hyphen and a simple UUID");
    let floor = cursor_of(&oldest).expect("a cursor");

    record_in_new_projects(&host, 1_000, 1).await;
    let rows = host.rows();
    assert_eq!((rows.len(), host.floor()), (MAX_ACTIVITY_ROWS, floor));
    assert!(rows.iter().all(|row| row.key() != oldest));
    let newest = rows.last().expect("rows");
    assert_eq!(newest.evicted_through, floor);
    assert_eq!(
        cursor_of(&newest.key()).expect("a cursor") + 1,
        host.store.head(),
        "a row's id starts with its own cursor; its eviction follows"
    );

    let host = host.reopen();
    assert_eq!((host.rows(), host.floor()), (rows.clone(), floor));

    let refused = host.decide(|tx| {
        tx.record_activity(failed_in("mission"));
        Err(invalid())
    });
    assert!(refused.await.is_err());
    assert_eq!((host.rows(), host.floor()), (rows.clone(), floor));

    let newest = newest.key();
    host.write(move |tx| assert!(tx.remove::<v1::ActivityEvent>(&newest).is_some()))
        .await;
    assert_eq!(host.floor(), floor);
    host.write(|tx| {
        let ids: Vec<String> = tx.rows::<v1::ActivityEvent>().keys().cloned().collect();
        for id in ids {
            tx.remove::<v1::ActivityEvent>(&id);
        }
    })
    .await;
    assert_eq!((host.rows().len(), host.floor()), (0, floor));
    record_in_new_projects(&host, 0, 1).await;
    assert_eq!(host.rows()[0].evicted_through, floor);
}

async fn full_journal() -> Host {
    let host = Host::open();
    for batch in 0..20 {
        record_in_new_projects(&host, batch * 50, 50).await;
    }
    host
}

async fn run_sql(host: &Host, sql: &'static str) {
    let run = host
        .store
        .run(move |writer| writer.conn().execute_batch(sql));
    run.await.expect("run").expect("sql");
}

#[tokio::test]
async fn a_floor_already_staged_rolls_back_with_its_transaction() {
    let host = full_journal().await;
    run_sql(
        &host,
        "CREATE TRIGGER refuse BEFORE INSERT ON entities WHEN NEW.kind = 'activity' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .await;
    let rows = host.rows();
    let refused = host.store.run(|writer| {
        writer.internal(|tx| {
            tx.record_activity(failed_in("mission"));
            Ok(())
        })
    });
    assert!(refused.await.expect("run").is_err());
    assert_eq!((host.rows() == rows, host.floor()), (true, 0));
    run_sql(&host, "DROP TRIGGER refuse;").await;
    record_in_new_projects(&host, 1_000, 1).await;
    let floor = cursor_of(&rows[0].key()).expect("a cursor");
    assert_eq!(host.floor(), floor, "the next one moves it");
}

#[tokio::test]
async fn an_unreadable_floor_is_never_overwritten() {
    for is_full in [false, true] {
        let host = if is_full {
            full_journal().await
        } else {
            Host::open()
        };
        host.write(|tx| set_meta(tx.sql(), ACTIVITY_FLOOR_KEY, "forty").expect("meta"))
            .await;
        let rows = host.rows();
        host.write(|tx| {
            put_mission(tx, "mission", "project");
            tx.record_activity(failed_in("mission"));
        })
        .await;
        assert_eq!(host.rows(), rows, "nothing is written or evicted");
        assert!(
            host.store.read_sql_blocking(activity_floor).is_err(),
            "full: {is_full}"
        );
        assert_eq!(
            host.store.state.read().tables.missions.len(),
            1,
            "it commits"
        );
    }
}
