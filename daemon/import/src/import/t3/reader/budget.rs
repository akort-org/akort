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
    /// For the family index alone.
    pub family: Share,
    /// Kept for the native session ids, which may also spend what the family index leaves.
    pub ownership: Share,
}

/// One part of the budget that the family index and the ownership reads share.
#[derive(Debug, Clone, Copy)]
pub(super) struct Share {
    pub rows: u64,
    pub bytes: u64,
    pub steps: u64,
}

impl Limits {
    pub(super) const DEFAULT: Self = Self {
        rows: 100_000,
        bytes: 64 * 1024 * 1024,
        // 100,000 rows at 500 steps each, about 3 s.
        outline_steps: 50_000_000,
        // 10 steps for each message read: 2 million messages in one thread, about 1.3 s.
        statement_steps: 20_000_000,
        // At most about 300 steps for each listed V2 thread: 330,000 threads, over three times the 100,000 a list passes.
        list_steps: 100_000_000,
        family: Share {
            // The caps in family/evidence.rs add up to 500,000 and the lists to 200,000; the rest is for lookups by id.
            rows: 1_000_000,
            // With `ownership`, 64 MiB: about 160,000 rows of three ids.
            bytes: 48 * 1024 * 1024,
            // Two scans of 100,000 threads at 150 steps, two sorted lists at 150, 300,000 links and 200,000 lookups at 60.
            steps: 90_000_000,
        },
        ownership: Share {
            // Five tables of 200,000 rows.
            rows: 1_000_000,
            // About 100,000 rows of two ids and a name.
            bytes: 16 * 1024 * 1024,
            // 1,000,000 rows at 50 steps each.
            steps: 50_000_000,
        },
    };
}

/// What the family and ownership reads of both databases have spent together.
pub(super) struct FamilyBudget {
    family: Share,
    ownership: Share,
    released: Cell<bool>,
    /// The last read did not fit; `release` clears it.
    stopped: Cell<bool>,
    warned: Cell<bool>,
    rows: Cell<u64>,
    bytes: Cell<u64>,
    steps: Cell<u64>,
}

impl FamilyBudget {
    pub(super) fn new(family: Share, ownership: Share) -> Self {
        Self {
            family,
            ownership,
            released: Cell::new(false),
            stopped: Cell::new(false),
            warned: Cell::new(false),
            rows: Cell::new(0),
            bytes: Cell::new(0),
            steps: Cell::new(0),
        }
    }

    pub(super) fn release(&self) {
        if !self.released.replace(true) {
            self.stopped.set(false);
            self.warned.set(false);
        }
    }

    fn limit(&self) -> Share {
        if !self.released.get() {
            return self.family;
        }
        Share {
            rows: self.family.rows + self.ownership.rows,
            bytes: self.family.bytes + self.ownership.bytes,
            steps: self.family.steps + self.ownership.steps,
        }
    }

    pub(super) fn steps_left(&self) -> u64 {
        self.limit().steps.saturating_sub(self.steps.get())
    }

    pub(super) fn add_steps(&self, steps: u64) {
        self.steps.set(self.steps.get().saturating_add(steps));
    }

    pub(super) fn is_spent(&self) -> bool {
        self.stopped.get() || self.steps_left() == 0
    }

    /// False when the row does not fit; it is then not charged, so it takes nothing from the reserve.
    pub(super) fn take_row(&self, bytes: u64) -> bool {
        let limit = self.limit();
        let rows = self.rows.get() + 1;
        let bytes = self.bytes.get().saturating_add(bytes);
        let fits = rows <= limit.rows && bytes <= limit.bytes;
        if fits {
            self.rows.set(rows);
            self.bytes.set(bytes);
        } else {
            self.stopped.set(true);
        }
        fits
    }

    /// Warns once for the family index and once for the ownership reads after it.
    pub(super) fn warn_spent(&self) {
        if self.warned.replace(true) {
            return;
        }
        let limit = self.limit();
        tracing::warn!(
            reason = "umcode_family_budget",
            ownership = self.released.get(),
            rows = self.rows.get(),
            bytes = self.bytes.get(),
            steps = self.steps.get(),
            max_rows = limit.rows,
            max_bytes = limit.bytes,
            max_steps = limit.steps
        );
    }
}
