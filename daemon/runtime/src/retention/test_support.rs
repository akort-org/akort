//! A real daemon whose event log a test fills and prunes, with both its clocks in the test's hands.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_proto::v1;
use chrono::TimeDelta;
use rusqlite::Connection;

#[cfg(test)]
use super::Pruned;
use super::{Limits, Retention};
use crate::clock::ManualClock;
#[cfg(test)]
use crate::clock::digest_hex;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::DaemonError;
use crate::fixture::at;
use crate::mesh::clock::FakeBootClock;
use crate::storage::codec::{self, MIN_ROW_BYTES};
use crate::storage::{LogBounds, PruneLimits, PrunedBatch, log_bounds};
use crate::transcript::test_support::Rng;

#[doc(hidden)]
pub const DAY_MS: i64 = super::DAY_MS;

/// Two small batches a pass, passes in quick succession, at most `cap` logged bytes.
#[doc(hidden)]
pub fn fast_retention(daemon: &AkortDaemon, cap: i64, pass_rows: u64) -> Retention {
    let fast = Limits {
        prune: PruneLimits {
            max_logged_bytes: cap,
            batch_rows: pass_rows / 2,
            ..KEEP
        },
        pass_batches: 2,
        pause: Duration::from_millis(1),
        follow_up: Duration::from_millis(5),
        at_cap: Duration::from_millis(20),
    };
    Retention::with_limits(daemon, fast)
}

pub(crate) const THREAD: &str = "thread-retention";

/// Prunes nothing; a test lowers the one limit it is about.
#[doc(hidden)]
pub const KEEP: PruneLimits = PruneLimits {
    max_age_ms: i64::MAX,
    max_logged_bytes: i64::MAX,
    batch_rows: u64::MAX,
    batch_bytes: i64::MAX,
};

pub(crate) fn row(id: &str, ordinal: u64, text: &str) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: id.into(),
            revision: 1,
            ..Default::default()
        }),
        thread_id: THREAD.into(),
        turn_id: "turn-1".into(),
        ordinal,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "agent".into(),
            text: text.into(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Random printable text, the same for one `seed`, that still takes `stored_bytes` once compressed.
fn text(seed: u64, stored_bytes: usize) -> String {
    let mut rng = Rng((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut text = String::new();
    loop {
        let stored = codec::encode(text.as_bytes(), MIN_ROW_BYTES).expect("encode");
        let missing = stored_bytes.saturating_sub(stored.body.len());
        if missing == 0 {
            return text;
        }
        text.extend((0..missing).map(|_| char::from(b' ' + rng.below(95) as u8)));
    }
}

#[doc(hidden)]
pub struct Rig {
    pub(crate) dir: PathBuf,
    pub(crate) wall: Arc<ManualClock>,
    pub(crate) boot: Arc<FakeBootClock>,
    #[doc(hidden)]
    pub daemon: Arc<AkortDaemon>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Rig {
    #[doc(hidden)]
    pub fn open(seeded: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-retention-{}", uuid::Uuid::now_v7()));
        let wall = Arc::new(ManualClock::new(at(10, 0)));
        let boot = Arc::new(FakeBootClock::new(at(10, 0).timestamp_millis()));
        let mut config = DaemonConfig::new(&dir)
            .with_clock(wall.clone())
            .with_mesh_clock(boot.clone());
        if seeded {
            config = config.with_atlas_seed();
        }
        let daemon = crate::daemon::test_support::template::open(config).expect("open daemon");
        Self {
            dir,
            wall,
            boot,
            daemon,
        }
    }

    /// Drops the daemon as a crash between two writer jobs would and opens its database again.
    #[cfg(test)]
    pub(crate) fn reopen(&mut self) {
        self.daemon.shutdown();
        self.daemon = AkortDaemon::open(
            DaemonConfig::new(&self.dir)
                .with_clock(self.wall.clone())
                .with_mesh_clock(self.boot.clone()),
        )
        .expect("reopen daemon");
    }

    /// Time passes: both clocks move.
    #[doc(hidden)]
    pub fn pass(&self, ms: i64) {
        self.wall.advance(TimeDelta::milliseconds(ms));
        self.boot.advance(Duration::from_millis(ms as u64));
    }

    /// The wall clock is set; no time passes.
    #[cfg(test)]
    pub(crate) fn set_wall(&self, by_ms: i64) {
        self.wall.advance(TimeDelta::milliseconds(by_ms));
    }

    #[doc(hidden)]
    pub async fn host(
        &self,
        write: impl FnOnce(&mut crate::storage::Tx) -> Result<(), crate::error::Rejection>
        + Send
        + 'static,
    ) {
        let done = self.daemon.host(write).await;
        done.expect("host").expect("accepted");
    }

    /// Commits rows `ordinals` of the thread in one transaction, one event each of at least `text_bytes` stored.
    #[doc(hidden)]
    pub async fn say(&self, ordinals: std::ops::Range<u64>, text_bytes: usize) {
        let head = self.daemon.head();
        self.host(move |tx| {
            for ordinal in ordinals {
                tx.put(row(
                    &format!("row-{ordinal:06}"),
                    ordinal,
                    &text(ordinal, text_bytes),
                ));
            }
            Ok(())
        })
        .await;
        // A running prune may have taken some already, but never the newest.
        let smallest: i64 = self.sql(|sql| {
            let smallest = "SELECT MIN(octet_length(body)) FROM event_log
                 WHERE aggregate_kind = 'transcript' AND cursor > ?1";
            Ok(sql.query_row(smallest, [head as i64], |row| row.get(0))?)
        });
        assert!(smallest >= text_bytes as i64, "{smallest} of {text_bytes}");
    }

    #[doc(hidden)]
    pub async fn write_sql(&self, statement: &'static str) {
        self.host(move |tx| {
            tx.sql.execute_batch(statement).expect("statement");
            Ok(())
        })
        .await;
    }

    pub(crate) fn sql<R>(&self, read: impl FnOnce(&Connection) -> Result<R, DaemonError>) -> R {
        self.daemon.store.read_sql_blocking(read).expect("read")
    }

    #[doc(hidden)]
    pub fn bounds(&self) -> LogBounds {
        let (env, epoch) = (self.daemon.environment_id(), self.daemon.stream_epoch());
        self.sql(|sql| log_bounds(sql, env, epoch))
    }

    /// Every logged event of this stream as `(cursor, bytes)`.
    #[doc(hidden)]
    pub fn log(&self) -> Vec<(u64, i64)> {
        let epoch = self.daemon.stream_epoch();
        self.sql(|sql| {
            let mut stmt = sql.prepare(
                "SELECT cursor, LENGTH(body) + COALESCE(LENGTH(scope), 0) FROM event_log
                 WHERE stream_epoch = ?1 ORDER BY cursor",
            )?;
            let rows = stmt.query_map([epoch], |row| {
                Ok((row.get::<_, i64>(0)? as u64, row.get(1)?))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    #[cfg(test)]
    pub(crate) fn cursors(&self) -> Vec<u64> {
        self.log().into_iter().map(|(cursor, _)| cursor).collect()
    }

    /// The running total, asserted equal to a recount of every stored event.
    #[doc(hidden)]
    pub fn logged_bytes(&self) -> i64 {
        self.sql(|sql| {
            // One snapshot for both, or a prune can commit in between.
            let sql = sql.unchecked_transaction()?;
            let total: i64 =
                sql.query_row("SELECT logged_bytes FROM event_log_usage", [], |row| {
                    row.get(0)
                })?;
            let recount: i64 = sql.query_row(
                "SELECT COALESCE(SUM(LENGTH(body) + COALESCE(LENGTH(scope), 0)), 0) FROM event_log",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(total, recount, "running total against a recount");
            Ok(total)
        })
    }

    /// `(table, rows, digest)` of everything a prune must leave alone.
    #[cfg(test)]
    pub(crate) fn other_tables(&self) -> Vec<(String, usize, String)> {
        self.sql(|sql| {
            let tables: Vec<String> = sql
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                     AND name NOT IN ('event_log', 'event_log_usage', 'event_log_floor') ORDER BY name",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            for held in ["transcript_items", "transcript_refs", "entities", "receipts", "outbox"] {
                assert!(tables.iter().any(|table| table == held), "{held}");
            }
            let mut digests = Vec::new();
            for table in tables {
                let mut stmt = sql.prepare(&format!("SELECT * FROM \"{table}\""))?;
                let width = stmt.column_count();
                let mut rows: Vec<String> = stmt
                    .query_map([], |row| {
                        let values = (0..width).map(|n| row.get::<_, rusqlite::types::Value>(n));
                        Ok(format!("{:?}", values.collect::<Result<Vec<_>, _>>()?))
                    })?
                    .collect::<Result<_, _>>()?;
                rows.sort();
                let parts: Vec<&[u8]> = rows.iter().map(|row| row.as_bytes()).collect();
                digests.push((table, rows.len(), digest_hex(&parts)));
            }
            Ok(digests)
        })
    }

    pub(crate) async fn try_prune(&self, limits: PruneLimits) -> Result<PrunedBatch, DaemonError> {
        let now_ms = self.daemon.now().timestamp_millis();
        let store = &self.daemon.store;
        store
            .run(move |writer| writer.prune_events(&limits, now_ms))
            .await?
    }

    /// One production batch at the wall clock's time.
    #[doc(hidden)]
    pub async fn prune(&self, limits: PruneLimits) -> PrunedBatch {
        self.try_prune(limits).await.expect("prune")
    }

    /// Deletes every event up to `through`, by size.
    #[doc(hidden)]
    pub async fn prune_through(&self, through: u64) {
        let freed = self
            .log()
            .into_iter()
            .filter(|(cursor, _)| *cursor <= through);
        let max_logged_bytes = self.logged_bytes() - freed.map(|(_, bytes)| bytes).sum::<i64>();
        self.prune(PruneLimits {
            max_logged_bytes,
            ..KEEP
        })
        .await;
        assert_eq!(self.bounds().pruned_through, through);
    }

    #[cfg(test)]
    pub(crate) async fn prune_pass(&self, limits: Limits) -> Pruned {
        Retention::with_limits(&self.daemon, limits)
            .pass(&self.daemon)
            .await
    }
}
