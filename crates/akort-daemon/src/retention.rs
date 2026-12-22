//! Keeps the event log to 7 days and 2 GiB, deleting only events: rows, receipts and intents never expire here.

use std::time::Duration;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::storage::{PruneLimits, PrunedBatch, Removed};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// What one maintenance tick may delete.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub prune: PruneLimits,
    /// Batches in one tick; the rest waits for the next.
    pub tick_batches: u32,
    /// Left to other writers between two batches.
    pub pause: Duration,
}

pub(crate) const LIMITS: Limits = Limits {
    prune: PruneLimits {
        max_age_ms: 7 * DAY_MS,
        max_logged_bytes: 2 << 30,
        batch_rows: 256,
        batch_bytes: 1 << 20,
    },
    tick_batches: 256,
    pause: Duration::from_millis(10),
};

/// A wall clock further ahead of the elapsed time than this was set, not slewed.
const CLOCK_STEP_MS: i64 = 60_000;

/// What one tick deleted, over all its batches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Pruned {
    pub aged: Removed,
    pub oversize: Removed,
    pub pruned_through: u64,
    pub logged_bytes: i64,
    /// Events were still due when the tick ended.
    pub more: bool,
}

impl Pruned {
    fn add(&mut self, batch: PrunedBatch) {
        self.aged.add(batch.aged);
        self.oversize.add(batch.oversize);
        self.pruned_through = batch.pruned_through;
        self.logged_bytes = batch.logged_bytes;
        self.more = batch.more;
    }

    fn reason(&self) -> &'static str {
        match (self.aged.rows > 0, self.oversize.rows > 0) {
            (true, true) => "age+size",
            (true, false) => "age",
            (false, true) => "size",
            (false, false) => "none",
        }
    }
}

/// The retention state one maintenance loop carries between ticks.
pub(crate) struct Retention {
    limits: Limits,
    /// The lowest wall-clock time minus boottime seen, so setting the clock forward ages no event.
    offset_ms: i64,
    reported_step_ms: i64,
}

impl Retention {
    /// Made right after open: a clock set forward later is told from time that passed.
    pub(crate) fn new(daemon: &AkortDaemon) -> Self {
        Self::with_limits(daemon, LIMITS)
    }

    pub(crate) fn with_limits(daemon: &AkortDaemon, limits: Limits) -> Self {
        Self {
            limits,
            offset_ms: daemon.now().timestamp_millis() - boottime_ms(daemon),
            reported_step_ms: 0,
        }
    }

    /// Wall-clock time as far as elapsed time vouches for it: never ahead of the clock, and behind it once it was set forward.
    fn now_ms(&mut self, daemon: &AkortDaemon) -> i64 {
        let (boottime, wall) = (boottime_ms(daemon), daemon.now().timestamp_millis());
        self.offset_ms = self.offset_ms.min(wall - boottime);
        let now = boottime + self.offset_ms;
        let step_ms = wall - now;
        if (step_ms - self.reported_step_ms).abs() > CLOCK_STEP_MS {
            tracing::warn!(
                step_ms,
                "the wall clock moved ahead of elapsed time; event ages ignore the difference until restart"
            );
            self.reported_step_ms = step_ms;
        }
        now
    }

    /// Deletes what is due, batch by batch through the writer's queue, and logs it once.
    pub(crate) async fn tick(&mut self, daemon: &AkortDaemon) -> Pruned {
        let now_ms = self.now_ms(daemon);
        let limits = self.limits;
        let mut shutdown = daemon.shutdown_receiver();
        let mut pruned = Pruned::default();
        for _ in 0..limits.tick_batches {
            if *shutdown.borrow() {
                break;
            }
            let batch = daemon
                .store
                .run(move |writer| writer.prune_events(&limits.prune, now_ms))
                .await
                .and_then(|batch| batch);
            match batch {
                Ok(batch) => pruned.add(batch),
                Err(DaemonError::WriterStopped) => break,
                Err(error) => {
                    tracing::error!(%error, "event log batch not pruned; its events are kept until the next tick");
                    break;
                }
            }
            if !pruned.more {
                break;
            }
            tokio::select! {
                _ = shutdown.wait_for(|stopped| *stopped) => break,
                () = tokio::time::sleep(limits.pause) => {}
            }
        }
        let (rows, bytes) = (
            pruned.aged.rows + pruned.oversize.rows,
            pruned.aged.bytes + pruned.oversize.bytes,
        );
        if rows > 0 {
            tracing::info!(
                rows,
                bytes,
                pruned_through = pruned.pruned_through,
                reason = pruned.reason(),
                remaining_bytes = pruned.logged_bytes,
                more_due = pruned.more,
                "pruned the event log"
            );
        }
        pruned
    }
}

fn boottime_ms(daemon: &AkortDaemon) -> i64 {
    daemon.mesh().clock().boottime().as_millis() as i64
}

#[cfg(test)]
mod tests;
