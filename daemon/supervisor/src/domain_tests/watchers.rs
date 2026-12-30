use std::sync::Arc;

use akort_daemon_mission::mission::watchers::*;
use akort_proto::v1::{self, IssueCode};

use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::issue;
use crate::fixture::{at, ids};
use crate::watchers::{due_cursors, recover_stranded, run_due};

fn seeded(label: &str) -> (Arc<AkortDaemon>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    (daemon, dir)
}

/// The fixture watcher's cursor snapshot and fingerprint, as `run_due` reads them outside the writer.
async fn snapshot(daemon: &AkortDaemon) -> (DueCursor, String) {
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

const CURSORS: &str = "SELECT COUNT(*) FROM watcher_cursors WHERE watcher_id = 'watcher-prs'";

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

async fn watch_pr(daemon: &AkortDaemon, enabled: bool) {
    let request = v1::WatchPrRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                entity_id: Some(ids::PR_248.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        enabled,
    };
    daemon
        .host(move |tx| crate::plan_engine::watch_pr(tx, &request).map(drop))
        .await
        .expect("host")
        .expect("watch pr");
}

#[tokio::test]
async fn watching_a_pr_again_gives_its_watcher_a_cursor() {
    let (daemon, dir) = seeded("watch-pr-cursor");
    assert_eq!(count(&daemon, CURSORS).await, 1, "seeded cursor");
    watch_pr(&daemon, true).await;
    watch_pr(&daemon, false).await;
    let enabled = |s: &crate::state::DaemonState| {
        s.get::<v1::Watcher>(ids::WATCHER_PRS)
            .map(|watcher| watcher.enabled)
    };
    assert_eq!(daemon.read(enabled), Some(false));
    daemon
        .host(|tx| {
            tx.sql
                .execute("DELETE FROM watcher_cursors", [])
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("delete cursor");
    assert_eq!(count(&daemon, CURSORS).await, 0);

    watch_pr(&daemon, true).await;
    assert_eq!(daemon.read(enabled), Some(true));
    assert_eq!(count(&daemon, CURSORS).await, 1, "cursor from watch_pr");
    run_due(&daemon, at(11, 0)).await.expect("run due");
    assert_eq!(
        (count(&daemon, RUNS).await, count(&daemon, WAKES).await),
        (1, 1)
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_woken_run_without_its_wake_key_is_refused() {
    let (daemon, dir) = seeded("watch-wake-key");
    run_due(&daemon, at(11, 0)).await.expect("run due");
    daemon
        .host(|tx| {
            tx.sql
                .execute("UPDATE watcher_runs SET outcome = 'woken'", [])
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("overwrite wake key");
    recover_stranded(&daemon, at(12, 0))
        .await
        .expect_err("the wake key is missing");
    let woken = "SELECT COUNT(*) FROM watcher_runs WHERE state = 'woken'";
    assert_eq!(count(&daemon, woken).await, 1);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
