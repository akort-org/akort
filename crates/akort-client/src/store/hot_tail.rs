//! Loaded messages of threads that nothing shows: how much is kept, for how long, and whether it is up to date.
//!
//! A thread is pinned while a `ThreadPin` or an interest in the whole thread holds it. Pinned windows have no limit.
//! The others are tails: their newest rows stay, so that going back to a thread shows them at once.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Weak};

use parking_lot::{Mutex, MutexGuard};

use super::state_cell::Operation;
use super::{AkortStore, Inner};

mod bounds;
mod feeds;
mod ledger;

pub(super) use feeds::Feeds;
pub(super) use ledger::HotTails;

/// How many pins hold each thread; it has its own lock, so a pin never waits for the reducer.
#[derive(Debug, Default)]
pub(super) struct PinnedThreads(Mutex<PinCounts>);

#[derive(Debug, Default)]
pub(super) struct PinCounts(BTreeMap<String, usize>);

impl PinnedThreads {
    /// While this is held no thread becomes pinned and no pin goes.
    pub(super) fn lock(&self) -> MutexGuard<'_, PinCounts> {
        self.0.lock()
    }
}

impl PinCounts {
    pub(super) fn contains(&self, thread_id: &str) -> bool {
        self.0.contains_key(thread_id)
    }

    fn threads(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    fn add(&mut self, thread_id: &str) {
        *self.0.entry(thread_id.to_owned()).or_insert(0) += 1;
    }

    /// Returns whether that was the thread's last pin.
    fn remove(&mut self, thread_id: &str) -> bool {
        let Some(count) = self.0.get_mut(thread_id) else {
            return false;
        };
        *count -= 1;
        let is_last = *count == 0;
        if is_last {
            self.0.remove(thread_id);
        }
        is_last
    }
}

/// Keeps one thread's window loaded; dropping it lets go.
#[must_use = "dropping the pin releases the thread at once"]
pub struct ThreadPin {
    pins: Arc<PinnedThreads>,
    store: Weak<Inner>,
    thread_id: String,
}

impl fmt::Debug for ThreadPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadPin")
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

impl ThreadPin {
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }
}

impl Drop for ThreadPin {
    fn drop(&mut self) {
        let is_last = self.pins.lock().remove(&self.thread_id);
        if is_last && let Some(store) = self.store.upgrade() {
            let thread_id = std::mem::take(&mut self.thread_id);
            store.state.submit(Operation::Unpin(thread_id));
        }
    }
}

impl AkortStore {
    /// Keeps the thread's window from being trimmed or evicted while the returned pin lives; pins add up.
    ///
    /// With the last one gone, and no interest open on the thread, its newest messages stay for a while.
    pub fn pin_thread(&self, thread_id: &str) -> ThreadPin {
        let pins = Arc::clone(&self.inner.pinned_threads);
        pins.lock().add(thread_id);
        ThreadPin {
            pins,
            store: Arc::downgrade(&self.inner),
            thread_id: thread_id.to_owned(),
        }
    }

    /// How many pins hold the thread now, for tests of what pins it; an open interest is not counted.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn thread_pins(&self, thread_id: &str) -> usize {
        let pins = self.inner.pinned_threads.lock();
        pins.0.get(thread_id).copied().unwrap_or(0)
    }
}
