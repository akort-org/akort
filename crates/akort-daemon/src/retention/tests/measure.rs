use std::time::Instant;

use super::*;

/// Prints one batch's time and WAL growth; it asserts no timing.
#[tokio::test]
#[ignore = "a measurement: run with --ignored --nocapture"]
async fn one_batch_time_and_wal_growth() {
    for (text_bytes, rows) in [(200, 20_000_u64), (3_000, 6_000)] {
        for batch_rows in [128, 256, 512, 1_024] {
            let rig = Rig::open(false);
            for first in (0..rows).step_by(20) {
                rig.say(first..first + 20, text_bytes).await;
            }
            rig.pass(8 * DAY_MS);
            let limits = PruneLimits {
                batch_rows,
                ..LIMITS.prune
            };
            let wal = rig.daemon.database_path().with_extension("sqlite3-wal");
            let side = Connection::open(rig.daemon.database_path()).expect("side connection");
            let (mut millis, mut grown, mut batches) = (Vec::new(), Vec::new(), Vec::new());
            for _ in 0..12 {
                side.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                    .expect("empty the WAL");
                let started = Instant::now();
                let batch = rig.prune(limits).await;
                millis.push(started.elapsed().as_secs_f64() * 1_000.0);
                grown.push(std::fs::metadata(&wal).expect("wal").len() / 1_024);
                batches.push((batch.aged.rows, batch.aged.bytes / 1_024));
            }
            millis.sort_by(f64::total_cmp);
            println!(
                "text {text_bytes}, batch_rows {batch_rows}: rows/KiB {:?}, ms median {:.1} max {:.1}, WAL KiB {:?}",
                batches[0], millis[6], millis[11], grown
            );
        }
    }
}
