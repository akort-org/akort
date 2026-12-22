//! Saves applied cursors in batches, so that applying a frame never waits for device storage.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::Notify;

use super::{Inner, State};
use crate::ClientError;
use crate::outbox::{AppliedCursor, LocalBatch};

/// How long applied cursors collect before one commit saves them all.
const FLUSH_WINDOW: Duration = Duration::from_millis(500);
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
struct AppliedMark {
    generation: u64,
    stream_epoch: String,
    cursor: u64,
}

/// The newest applied position of each interest that device storage does not have yet.
#[derive(Debug, Default)]
pub(super) struct CursorLedger {
    waiting: BTreeMap<String, AppliedMark>,
    writing: BTreeMap<String, AppliedMark>,
    is_flusher_running: bool,
}

impl CursorLedger {
    /// A newer generation wins even with a lower cursor: it may count from another epoch.
    fn note(&mut self, interest_id: &str, mark: AppliedMark) {
        let position = |mark: &AppliedMark| (mark.generation, mark.cursor);
        let is_newer = self
            .waiting
            .get(interest_id)
            .is_none_or(|known| position(known) < position(&mark));
        if is_newer {
            self.waiting.insert(interest_id.to_owned(), mark);
        }
    }

    /// Drops the marks of a closed or replaced interest, whose generations may start over.
    pub(super) fn forget(&mut self, interest_id: &str) {
        self.waiting.remove(interest_id);
        self.writing.remove(interest_id);
    }

    fn begin_write(&mut self) -> &BTreeMap<String, AppliedMark> {
        // Marks still here belong to a write that was abandoned halfway.
        self.requeue_writing();
        self.writing = std::mem::take(&mut self.waiting);
        &self.writing
    }

    fn requeue_writing(&mut self) {
        for (interest_id, mark) in std::mem::take(&mut self.writing) {
            self.waiting.entry(interest_id).or_insert(mark);
        }
    }

    fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.writing.is_empty()
    }
}

impl Inner {
    /// Records, under the lock that applied them, that all events up to `cursor` are in the view.
    pub(super) fn note_applied(
        self: &Arc<Self>,
        state: &mut State,
        interest_id: &str,
        generation: u64,
        cursor: u64,
    ) {
        let Some(stream_epoch) = state.table.applied(interest_id, generation, cursor) else {
            return;
        };
        let mark = AppliedMark {
            generation,
            stream_epoch,
            cursor,
        };
        state.cursors.note(interest_id, mark);
        self.ensure_flusher(state);
    }

    fn ensure_flusher(self: &Arc<Self>, state: &mut State) {
        if !std::mem::replace(&mut state.cursors.is_flusher_running, true) {
            tokio::spawn(run_flusher(
                Arc::downgrade(self),
                self.flush_cursors_now.clone(),
            ));
        }
    }

    /// Takes up the marks a closed store could not save; call after the link is marked open again.
    pub(super) fn resume_cursors(self: &Arc<Self>) {
        let mut state = self.state.lock();
        if !state.cursors.is_empty() {
            self.ensure_flusher(&mut state);
        }
    }

    /// Ends the current window early; a failed write is tried again at once.
    pub(super) fn hurry_cursors(&self) {
        if self.state.lock().cursors.is_flusher_running {
            self.flush_cursors_now.notify_one();
        }
    }

    /// Saves every waiting cursor in one commit, then acknowledges those whose generation is still current.
    pub(super) async fn flush_cursors(&self) -> Result<(), ClientError> {
        let _turn = self.cursor_write.lock().await;
        let mut batch = LocalBatch::new(self.scope.clone());
        batch.put_cursors = {
            let mut state = self.state.lock();
            let marks = state.cursors.begin_write().iter();
            marks
                .map(|(interest_id, mark)| AppliedCursor {
                    interest_id: interest_id.clone(),
                    stream_epoch: mark.stream_epoch.clone(),
                    cursor: mark.cursor,
                })
                .collect()
        };
        if batch.put_cursors.is_empty() {
            return Ok(());
        }
        let written = self.storage.commit(batch).await;
        let acks = {
            let mut state = self.state.lock();
            let State { table, cursors, .. } = &mut *state;
            if written.is_err() {
                cursors.requeue_writing();
            }
            std::mem::take(&mut cursors.writing)
                .into_iter()
                .filter_map(|(id, mark)| table.committed(&id, mark.generation, mark.cursor))
                .collect::<Vec<_>>()
        };
        for ack in acks {
            self.send(ack);
        }
        written
    }

    /// Ends the flusher once nothing waits, or when a closed store cannot save what does.
    fn stop_flusher(&self, has_failed: bool) -> bool {
        let mut state = self.state.lock();
        // Read under the state lock: a store reopened after this finds the flusher stopped and restarts it.
        let is_closed = self.uplink.lock().closed;
        let stops = state.cursors.is_empty() || (has_failed && is_closed);
        state.cursors.is_flusher_running = !stops;
        stops
    }
}

fn flush_pause(failures: u32) -> Duration {
    FLUSH_WINDOW
        .saturating_mul(1 << failures.min(10))
        .min(MAX_RETRY_PAUSE)
}

async fn run_flusher(store: Weak<Inner>, flush_now: Arc<Notify>) {
    let mut failures = 0u32;
    loop {
        tokio::select! {
            () = tokio::time::sleep(flush_pause(failures)) => {}
            () = flush_now.notified() => {}
        }
        let Some(inner) = store.upgrade() else {
            return;
        };
        match inner.flush_cursors().await {
            Ok(()) => failures = 0,
            Err(error) => {
                failures = failures.saturating_add(1);
                tracing::warn!(%error, failures, "applied cursors not saved; kept to try again");
            }
        }
        if inner.stop_flusher(failures > 0) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(generation: u64, stream_epoch: &str, cursor: u64) -> AppliedMark {
        AppliedMark {
            generation,
            stream_epoch: stream_epoch.into(),
            cursor,
        }
    }

    #[test]
    fn an_older_generation_or_cursor_never_replaces_a_newer_one() {
        let mut ledger = CursorLedger::default();
        ledger.note("a", mark(2, "e2", 5));
        ledger.note("a", mark(1, "e1", 90));
        ledger.note("a", mark(2, "e2", 4));
        assert_eq!(ledger.waiting["a"], mark(2, "e2", 5));
        ledger.note("a", mark(3, "e3", 1));
        assert_eq!(ledger.waiting["a"], mark(3, "e3", 1));
    }

    #[test]
    fn a_failed_write_keeps_its_marks_unless_newer_or_forgotten() {
        let mut ledger = CursorLedger::default();
        for id in ["kept", "newer", "closed"] {
            ledger.note(id, mark(1, "e", 1));
        }
        assert_eq!(ledger.begin_write().len(), 3);
        ledger.note("newer", mark(1, "e", 2));
        ledger.forget("closed");
        ledger.requeue_writing();
        assert!(ledger.writing.is_empty());
        assert_eq!(ledger.waiting["kept"], mark(1, "e", 1));
        assert_eq!(ledger.waiting["newer"], mark(1, "e", 2));
        assert!(!ledger.waiting.contains_key("closed"));
    }

    #[test]
    fn an_abandoned_write_is_part_of_the_next_one() {
        let mut ledger = CursorLedger::default();
        ledger.note("a", mark(1, "e", 1));
        ledger.begin_write();
        assert!(!ledger.is_empty());
        ledger.note("b", mark(1, "e", 2));
        assert_eq!(ledger.begin_write().len(), 2);
    }

    #[test]
    fn retries_slow_down_to_a_limit() {
        assert_eq!(flush_pause(0), FLUSH_WINDOW);
        assert_eq!(flush_pause(1), FLUSH_WINDOW * 2);
        assert_eq!(flush_pause(u32::MAX), MAX_RETRY_PAUSE);
    }
}
