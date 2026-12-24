//! The event log pruner against a real daemon, with both its clocks driven by the test.

use std::sync::Arc;
use std::time::Duration;

use akort_proto::v1;
use rusqlite::Connection;

use super::test_support::{KEEP, Rig, THREAD, row};
use super::{DAY_MS, LIMITS, Limits, Pruned, Retention};
use crate::error::DaemonError;
use crate::storage::PruneLimits;

mod batches;
mod clock;
mod measure;
mod schedule;
mod stream;
mod ticks;

/// Unhurried [`LIMITS`] with `prune` in their place.
fn limits(prune: PruneLimits) -> Limits {
    Limits {
        prune,
        pause: Duration::ZERO,
        ..LIMITS
    }
}
