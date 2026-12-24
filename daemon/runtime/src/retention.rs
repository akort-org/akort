//! Keeps the event log to 7 days and 2 GiB, deleting only events: rows, receipts and intents never expire here.

use std::time::Duration;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::storage::{PruneLimits, PrunedBatch, Removed};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// What the log may keep and how fast the rest is deleted.
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
pub struct Limits {
    pub prune: PruneLimits,
    /// Batches in one pass, so a pass never holds up other maintenance for long.
    pub pass_batches: u32,
    /// Left to other writers between two batches.
    pub pause: Duration,
    /// Until the next pass while events are still due, whatever the maintenance interval.
    pub follow_up: Duration,
    /// Until the next pass while the log sits at its size cap.
    pub at_cap: Duration,
}

impl Limits {
    fn pass_bytes(&self) -> i64 {
        self.prune
            .batch_bytes
            .saturating_mul(self.pass_batches.into())
    }
}

/// A batch takes about 18 ms, so passes delete over 4 times the SPEC section 3 load of 100 agents x 4 events/s x 4 KiB.
#[doc(hidden)]
pub const LIMITS: Limits = Limits {
    prune: PruneLimits {
        max_age_ms: 7 * DAY_MS,
        max_logged_bytes: 2 << 30,
        batch_rows: 256,
        batch_bytes: 1 << 20,
    },
    pass_batches: 64,
    pause: Duration::from_millis(10),
    follow_up: Duration::from_secs(5),
    at_cap: Duration::from_secs(60),
};

/// A wall clock further ahead of the elapsed time than this was set, not slewed.
const CLOCK_STEP_MS: i64 = 60_000;

/// What one pass deleted, over all its batches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct Pruned {
    pub aged: Removed,
    pub oversize: Removed,
    pub pruned_through: u64,
    pub logged_bytes: i64,
    /// Events were still due when the pass ended.
    pub more: bool,
    /// A batch was refused; only the next maintenance tick tries again.
    pub failed: bool,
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

/// The retention state one maintenance loop carries between passes.
#[doc(hidden)]
pub struct Retention {
    limits: Limits,
    /// The lowest wall-clock time minus boottime seen, so setting the clock forward ages no event.
    offset_ms: i64,
    reported_step_ms: i64,
}

impl Retention {
    /// Made right after open: a clock set forward later is told from time that passed.
    #[doc(hidden)]
    pub fn new(daemon: &AkortDaemon) -> Self {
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
    #[doc(hidden)]
    pub async fn pass(&mut self, daemon: &AkortDaemon) -> Pruned {
        let now_ms = self.now_ms(daemon);
        let limits = self.limits;
        let mut shutdown = daemon.shutdown_receiver();
        let mut pruned = Pruned::default();
        for _ in 0..limits.pass_batches {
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
                    tracing::error!(%error, "event log batch not pruned; its events are kept until the next maintenance tick");
                    pruned.failed = true;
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
        let over_bytes = pruned
            .logged_bytes
            .saturating_sub(limits.prune.max_logged_bytes);
        macro_rules! report {
            ($level:ident, $message:literal) => {
                tracing::$level!(
                    rows,
                    bytes,
                    pruned_through = pruned.pruned_through,
                    reason = pruned.reason(),
                    remaining_bytes = pruned.logged_bytes,
                    more_due = pruned.more,
                    $message
                )
            };
        }
        if over_bytes > limits.pass_bytes() {
            report!(
                warn,
                "pruned the event log, which is still over its size cap by more than one pass"
            );
        } else if rows > 0 {
            report!(info, "pruned the event log");
        }
        pruned
    }

    /// How soon to pass again without waiting for the next maintenance tick.
    #[doc(hidden)]
    pub fn next_pass(&self, last: &Pruned) -> Option<Duration> {
        if last.failed {
            None
        } else if last.more {
            Some(self.limits.follow_up)
        } else {
            (last.oversize.rows > 0).then_some(self.limits.at_cap)
        }
    }
}

fn boottime_ms(daemon: &AkortDaemon) -> i64 {
    daemon.mesh().clock().boottime().as_millis() as i64
}

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
