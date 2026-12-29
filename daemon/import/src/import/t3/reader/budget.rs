// SPDX-License-Identifier: AGPL-3.0-only
//! Read limits, and the progress handler that stops a statement before it returns a row.

use std::cell::Cell;
use std::ffi::c_int;

use rusqlite::Connection;

/// Virtual machine steps between two checks, at most about 0.1 ms.
const TICK: c_int = 1_000;

thread_local! {
    /// Steps left for the statement this thread runs through a `Reader`.
    static LEFT: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Makes the statements of `conn` stop once their allowance is used up.
pub(in crate::import::t3) fn meter(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.progress_handler(TICK, Some(tick))
}

fn tick() -> bool {
    let left = LEFT
        .get()
        .map(|left| left.saturating_sub(TICK.unsigned_abs().into()));
    LEFT.set(left);
    left == Some(0)
}

/// The allowance of one running statement; dropping it brings back the one it replaced.
pub(super) struct Allowance {
    granted: u64,
    outer: Option<u64>,
}

impl Allowance {
    pub(super) fn grant(steps: u64) -> Self {
        Self {
            granted: steps,
            outer: LEFT.replace(Some(steps)),
        }
    }

    pub(super) fn is_used_up(&self) -> bool {
        LEFT.get() == Some(0)
    }

    /// True when a statement of `steps` steps ran without a single check.
    pub(super) fn was_ignored(&self, steps: u64) -> bool {
        steps > 2 * u64::from(TICK.unsigned_abs()) && LEFT.get() == Some(self.granted)
    }
}

impl Drop for Allowance {
    fn drop(&mut self) {
        LEFT.set(self.outer);
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub rows: u64,
    pub bytes: u64,
    pub outline_steps: u64,
    pub statement_steps: u64,
    pub list_steps: u64,
}

impl Limits {
    pub(super) const DEFAULT: Self = Self {
        rows: 100_000,
        bytes: 64 * 1024 * 1024,
        // 100,000 rows at 500 steps each, about 3 s.
        outline_steps: 50_000_000,
        // 10 steps for each message read: 2 million messages in one thread, about 1.3 s.
        statement_steps: 20_000_000,
        // 58 steps for each 1 KB thread: five times the 18.4 million that 320 MB of them take.
        list_steps: 100_000_000,
    };
}
