use std::sync::Arc;

use akort_proto::v1::IssueCode;

use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::issue;
use crate::fixture::{at, ids};
use crate::mission::watchers::*;
use crate::watchers::{bootstrap_cursors, due_cursors};

fn seeded(label: &str) -> (Arc<AkortDaemon>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    (daemon, dir)
}

/// The fixture watcher's cursor snapshot and fingerprint, as `run_due` reads them outside the writer.
async fn snapshot(daemon: &AkortDaemon) -> (DueCursor, String) {
    bootstrap_cursors(daemon).await.expect("bootstrap");
    let cursor = due_cursors(
        daemon,
        at(11, 0).timestamp_millis(),
        Some(ids::WATCHER_PRS.into()),
    )
    .await
    .expect("due")
    .pop()
    .expect("fixture watcher due");
    let fp = daemon
        .read(|s| fingerprint(s, ids::WATCHER_PRS, &cursor.spec))
        .expect("fingerprint");
    (cursor, fp)
}

async fn count(daemon: &AkortDaemon, sql: &'static str) -> i64 {
    daemon
        .query_ledger(move |conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))
        .await
        .expect("count")
}

const RUNS: &str = "SELECT COUNT(*) FROM watcher_runs WHERE watcher_id = 'watcher-prs'";

const WAKES: &str =
    "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = 'agent-pr-watch'";

#[tokio::test]
async fn a_stale_cursor_snapshot_loses_the_claim_cas() {
    let (daemon, dir) = seeded("watch-cas");
    let (cursor, fp) = snapshot(&daemon).await;
    let now = at(11, 0);
    let (first, second) = (cursor.clone(), fp.clone());
    daemon
        .host(move |tx| run_trigger(tx, &first, &second, now))
        .await
        .expect("host")
        .expect("first claim");
    let lost = daemon
        .host(move |tx| run_trigger(tx, &cursor, &fp, now + chrono::Duration::seconds(1)))
        .await
        .expect("host")
        .expect_err("same-generation snapshot is stale");
    assert_eq!(lost.code(), Some(IssueCode::RevisionConflict));
    assert_eq!(
        (count(&daemon, RUNS).await, count(&daemon, WAKES).await),
        (1, 1)
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_claim_and_its_wake_roll_back_together() {
    let (daemon, dir) = seeded("watch-rollback");
    let (cursor, fp) = snapshot(&daemon).await;
    let crashed = daemon
        .host(move |tx| {
            run_trigger(tx, &cursor, &fp, at(11, 0))?;
            Err::<(), _>(issue(IssueCode::Unsupported))
        })
        .await
        .expect("host");
    assert!(crashed.is_err());
    assert_eq!(
        (count(&daemon, RUNS).await, count(&daemon, WAKES).await),
        (0, 0)
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM watcher_cursors WHERE watcher_id = 'watcher-prs' AND next_run_ms IS NULL"
        )
        .await,
        1
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
