//! What the session tells its observers besides a plain notify.

use gpui::EventEmitter;

use super::DesktopSession;

/// Separate from `cx.notify()`, which means UI state changed, because gpui merges the notifies of one flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    /// The snapshot was replaced by a newer store revision, or only the read marks of events changed.
    StoreChanged,
}

impl EventEmitter<SessionEvent> for DesktopSession {}
