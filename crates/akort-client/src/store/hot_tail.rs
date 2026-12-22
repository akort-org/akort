//! Threads a visible surface shows, which must keep their windows.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

use super::AkortStore;

/// How many pins hold each thread; it has its own lock, so a pin never waits for the reducer.
#[derive(Debug, Default)]
pub(super) struct PinnedThreads(Mutex<BTreeMap<String, usize>>);

impl PinnedThreads {
    #[cfg_attr(not(test), expect(dead_code, reason = "eviction reads it"))]
    pub(super) fn contains(&self, thread_id: &str) -> bool {
        self.0.lock().contains_key(thread_id)
    }
}

/// Keeps one thread's window loaded; dropping it lets go.
#[derive(Debug)]
#[must_use = "dropping the pin releases the thread at once"]
pub struct ThreadPin {
    pins: Arc<PinnedThreads>,
    thread_id: String,
}

impl ThreadPin {
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }
}

impl Drop for ThreadPin {
    fn drop(&mut self) {
        let mut pins = self.pins.0.lock();
        if let Some(count) = pins.get_mut(&self.thread_id) {
            *count -= 1;
            if *count == 0 {
                pins.remove(&self.thread_id);
            }
        }
    }
}

impl AkortStore {
    /// Keeps the thread's window from being trimmed or evicted while the returned pin lives; pins add up.
    pub fn pin_thread(&self, thread_id: &str) -> ThreadPin {
        let pins = Arc::clone(&self.inner.pinned_threads);
        *pins.0.lock().entry(thread_id.to_owned()).or_insert(0) += 1;
        ThreadPin {
            pins,
            thread_id: thread_id.to_owned(),
        }
    }
}
