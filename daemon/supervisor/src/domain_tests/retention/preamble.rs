use akort_daemon_kernel::mesh::failpoint::Point;

use super::*;
use crate::daemon::AkortDaemon;
use crate::mcp::preamble::{
    DeltaPreambleBuilder, PendingDeltaCursors, PreambleResult, commit_delivered_cursors,
};

const AGENT: &str = "agent-w001";

async fn deliver_from(rig: &Rig, cursor: u64) {
    let cursors = PendingDeltaCursors {
        critical_cursor_seq: cursor,
        normal_cursor_seq: cursor,
        reset_on_snapshot_expired: true,
    };
    let set = commit_delivered_cursors(&rig.daemon, AGENT, cursors).await;
    set.expect("set cursors");
}

/// Why the agent must reload, or `None` when its delta was built from events.
async fn expired(daemon: &AkortDaemon) -> Option<String> {
    let epoch = daemon.stream_epoch().to_owned();
    let builder = DeltaPreambleBuilder::new();
    let built = builder.build(daemon, AGENT, Some(&epoch)).await;
    match built.expect("preamble") {
        PreambleResult::SnapshotExpired { reason, .. } => Some(reason),
        _ => None,
    }
}

#[tokio::test]
async fn only_a_cursor_below_the_watermark_expires_the_snapshot() {
    let rig = crate::domain_tests::retention_rig(true);
    rig.say(1..11, 10).await;
    let head = rig.daemon.head();
    let floor = head - 4;
    rig.host(move |tx| {
        let hole = "DELETE FROM event_log WHERE cursor <= ?1";
        tx.sql.execute(hole, [head as i64 - 8]).expect("hole");
        Ok(())
    })
    .await;
    deliver_from(&rig, 1).await;
    assert_eq!(expired(&rig.daemon).await, None, "a hole is no prune");

    let kept: i64 = rig.log()[4..].iter().map(|(_, bytes)| bytes).sum();
    rig.write_sql(
        "UPDATE event_log_usage SET logged_bytes =
           (SELECT SUM(LENGTH(body) + COALESCE(LENGTH(scope), 0)) FROM event_log)",
    )
    .await;
    rig.prune(PruneLimits {
        max_logged_bytes: kept,
        ..KEEP
    })
    .await;
    assert_eq!(rig.bounds().pruned_through, floor);
    for (cursor, reason) in [
        (floor - 1, Some("event_log_pruned")),
        (floor, None),
        (floor + 1, None),
    ] {
        deliver_from(&rig, cursor).await;
        assert_eq!(expired(&rig.daemon).await.as_deref(), reason, "{cursor}");
    }
}

#[tokio::test]
async fn a_prune_between_two_scan_pages_expires_the_snapshot() {
    let rig = crate::domain_tests::retention_rig(true);
    let start = rig.daemon.head();
    rig.say(1..1_201, 10).await;
    deliver_from(&rig, start).await;
    assert_eq!(expired(&rig.daemon).await, None, "three pages, unpruned");

    let points = rig.daemon.mesh().failpoints();
    let between = points.barrier(Point::PreambleBetweenEventPages);
    let daemon = rig.daemon.clone();
    let scan = tokio::spawn(async move { expired(&daemon).await });
    let reached = tokio::time::timeout(Duration::from_secs(10), between.reached()).await;
    reached.expect("the first page was read");
    rig.prune_through(rig.daemon.head() - 100).await;
    between.release();
    let reason = scan.await.expect("join");
    assert_eq!(reason.as_deref(), Some("event_log_pruned"));
}
