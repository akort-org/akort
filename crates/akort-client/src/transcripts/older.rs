//! What is known about the messages before a window.

/// The host's opaque position of the next older page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageToken(pub(crate) String);

/// Whether messages older than a window exist, and how loading them stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OlderState {
    /// The host has messages before the first row of the window.
    pub has_more: bool,
    /// An older page is in flight.
    pub loading: bool,
    /// Why the last older page failed; cleared by the next attempt.
    pub error: Option<String>,
    /// `None` until a tail fetch names one, and again after a trim.
    pub(crate) page_token: Option<PageToken>,
}

/// How one `AkortStore::load_older` call ended; a failed fetch is the call's error instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadOlder {
    /// The page was installed and added this many rows.
    Loaded { rows: usize },
    /// The window already starts at the first message.
    NothingOlder,
    /// Another call for this thread is still in flight.
    AlreadyLoading,
    /// The window was replaced, trimmed or closed meanwhile, so the page was dropped.
    Superseded,
    /// The thread has no window to extend, or no page has confirmed the one it has yet.
    NotResident,
}
