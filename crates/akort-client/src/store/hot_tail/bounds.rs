//! Keeps unpinned windows within their limits. It runs before each publish and looks at changed threads only.

use std::sync::Arc;

use super::PinCounts;
use crate::store::transcript_tail::whole_thread;
use crate::store::{MAX_TAIL_BYTES, MAX_TAIL_ROWS, State};
use crate::sync::InterestSpec;
use crate::transcripts::ThreadWindow;

impl State {
    /// Whether an interest in the whole thread is open, live or not.
    pub(in crate::store) fn is_shown(&self, thread_id: &str) -> bool {
        self.table
            .specs()
            .any(|spec| whole_thread(spec) == Some(thread_id))
    }

    pub(in crate::store) fn is_pinned(&self, pins: &PinCounts, thread_id: &str) -> bool {
        pins.contains(thread_id) || self.is_shown(thread_id)
    }

    /// A new interest may hold a thread whose rows do not change with it.
    pub(in crate::store) fn enter_thread(&mut self, spec: &InterestSpec) {
        if let Some(thread_id) = whole_thread(spec) {
            self.tails.recheck(thread_id);
        }
    }

    /// Trims and counts every thread that changed since the last call, then evicts until all bounds hold.
    pub(in crate::store) fn settle_tails(&mut self, pins: &PinCounts) {
        let mut due = self.tails.take_due();
        if self.view.transcript.has_touched() {
            for thread_id in Arc::make_mut(&mut self.view.transcript).take_touched() {
                due.entry(thread_id).or_insert(false);
            }
        }
        for (thread_id, is_visit) in &due {
            self.settle_thread(pins, thread_id, *is_visit);
        }
        self.evict_excess(pins);
        if self.view.transcript.has_touched() {
            // What trimming and evicting touched is in the books already.
            Arc::make_mut(&mut self.view.transcript).take_touched();
        }
    }

    fn settle_thread(&mut self, pins: &PinCounts, thread_id: &str, is_visit: bool) {
        if self.view.transcript.thread(thread_id).is_none() {
            self.tails.forget(thread_id);
            return;
        }
        if self.is_pinned(pins, thread_id) {
            self.tails.hold(thread_id);
            return;
        }
        let was_left = is_visit || self.tails.is_held(thread_id);
        if was_left {
            self.trim_thread(pins, thread_id, MAX_TAIL_ROWS);
        }
        self.cut_front(thread_id, |window| {
            window.excess(MAX_TAIL_ROWS, MAX_TAIL_BYTES)
        });
        if let Some(window) = self.view.transcript.thread(thread_id) {
            let (bytes, is_overheard) = (window.encoded_bytes(), window.is_provisional());
            self.tails.keep(thread_id, bytes, was_left, is_overheard);
        }
    }

    fn evict_excess(&mut self, pins: &PinCounts) {
        if self.tails.broken_bound().is_none() {
            return;
        }
        // A pin does not announce itself, so its thread may still be counted.
        for thread_id in pins.threads() {
            if self.view.transcript.thread(thread_id).is_some() {
                self.tails.hold(thread_id);
            }
        }
        while let Some(reason) = self.tails.broken_bound() {
            let Some(thread_id) = self.tails.first_to_go() else {
                return;
            };
            self.evict_thread(&thread_id, reason);
        }
    }

    /// Forgets the thread's loaded rows but not its summary.
    fn evict_thread(&mut self, thread_id: &str, reason: &'static str) {
        self.tails.forget(thread_id);
        let evicted = Arc::make_mut(&mut self.view.transcript).remove_thread(thread_id);
        self.view.sync_threads_with_older(thread_id);
        let (rows, bytes) = evicted.map_or((0, 0), |window| (window.len(), window.encoded_bytes()));
        tracing::debug!(%thread_id, rows, bytes, reason, "loaded messages of a thread evicted");
    }

    /// Keeps the newest `rows` messages of a thread, and every message of a pinned one; returns how many it dropped.
    pub(in crate::store) fn trim_thread(
        &mut self,
        pins: &PinCounts,
        thread_id: &str,
        rows: usize,
    ) -> usize {
        if self.is_pinned(pins, thread_id) {
            return 0;
        }
        self.cut_front(thread_id, |window| window.len().saturating_sub(rows))
    }

    /// Drops as many of the thread's oldest rows as `excess` says; an older page in flight no longer fits then.
    fn cut_front(&mut self, thread_id: &str, excess: impl Fn(&ThreadWindow) -> usize) -> usize {
        let window = self.view.transcript.thread(thread_id);
        let dropped = window.map_or(0, |window| excess(window));
        if dropped == 0 {
            return 0;
        }
        let generation = self.begin_refresh();
        let kept = Arc::make_mut(&mut self.view.transcript).change_thread(thread_id, |window| {
            window.trim_front_to(window.len() - dropped);
            window.supersede(generation);
            window.len()
        });
        self.view.sync_threads_with_older(thread_id);
        tracing::debug!(%thread_id, dropped, kept, "oldest loaded messages dropped");
        dropped
    }
}
