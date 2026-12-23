//! Bookkeeping for one background scan: a single flight, and no stale result after an invalidation or reset.

use std::sync::{Arc, Weak};

/// Handed to a running scan; dropping it without settling frees the slot again.
pub(crate) struct ScanTicket {
    epoch: u64,
    alive: Arc<()>,
}

#[derive(Debug, Default)]
pub(crate) struct ScanSlot {
    epoch: u64,
    settled: Option<u64>,
    in_flight: Weak<()>,
}

impl ScanSlot {
    /// `None` while a scan runs or when the last result is still current.
    pub(crate) fn begin(&mut self) -> Option<ScanTicket> {
        if !self.is_pending() || self.in_flight.strong_count() > 0 {
            return None;
        }
        let alive = Arc::new(());
        self.in_flight = Arc::downgrade(&alive);
        Some(ScanTicket {
            epoch: self.epoch,
            alive,
        })
    }

    /// Whether the result of `ticket` may be stored; a refused scan has to run again.
    pub(crate) fn settle(&mut self, ticket: ScanTicket) -> bool {
        let own = std::ptr::eq(self.in_flight.as_ptr(), Arc::as_ptr(&ticket.alive));
        let current = own && ticket.epoch == self.epoch;
        if current {
            self.settled = Some(self.epoch);
        }
        current
    }

    pub(crate) fn invalidate(&mut self) {
        self.epoch += 1;
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.settled != Some(self.epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_scan_runs_at_a_time_and_an_invalidated_one_is_refused() {
        let mut slot = ScanSlot::default();
        let first = slot.begin().expect("first scan starts");
        assert!(slot.begin().is_none(), "one scan in flight");

        slot.invalidate();
        assert!(slot.begin().is_none(), "the old scan is still running");
        assert!(!slot.settle(first), "a stale scan is refused");
        assert!(slot.is_pending());

        let second = slot.begin().expect("the refused scan runs again");
        assert!(slot.settle(second));
        assert!(!slot.is_pending());
        assert!(slot.begin().is_none(), "the result is current");
    }

    #[test]
    fn a_dropped_or_replaced_scan_neither_blocks_nor_settles_the_slot() {
        let mut slot = ScanSlot::default();
        drop(slot.begin().expect("scan starts"));
        let abandoned = slot.begin().expect("a dropped scan frees the slot");

        slot = ScanSlot::default();
        assert!(!slot.settle(abandoned), "a reset slot refuses older scans");
        assert!(slot.begin().is_some());
    }
}
