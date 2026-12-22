//! What is known about the messages before a window.

use std::sync::atomic::{AtomicU64, Ordering};

/// The host's opaque position of the next older page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageToken(pub(crate) String);

/// Names one read of a thread's messages, from the request to the last page of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ReadId(u64);

impl ReadId {
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Whether messages older than a window exist, and how loading them stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OlderState {
    /// The host has messages before the first row of the window.
    pub has_more: bool,
    /// An older page is in flight.
    pub loading: bool,
    /// Why the last older page failed; cleared by the next attempt.
    pub error: Option<String>,
    /// Names the oldest row; `None` until a page that starts there is loaded, and again after a trim.
    pub(crate) page_token: Option<PageToken>,
    /// The `load_older` call behind `loading`; only that call may install a page or clear it.
    pub(crate) load: Option<ReadId>,
}

impl OlderState {
    pub(crate) fn begin_load(&mut self, load: ReadId) {
        self.loading = true;
        self.load = Some(load);
        self.error = None;
    }

    pub(crate) fn end_load(&mut self) {
        self.loading = false;
        self.load = None;
    }
}

/// How one `AkortStore::load_older` call ended; a failed fetch is the call's error instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadOlder {
    /// The page was installed and added this many rows, or replaced a window it did not reach.
    Loaded { rows: usize },
    /// The window already starts at the first message.
    NothingOlder,
    /// Another call for this thread is still in flight.
    AlreadyLoading,
    /// The window was replaced, trimmed or closed meanwhile, so the page was dropped.
    Superseded,
    /// The thread has no window to extend.
    NotResident,
}
