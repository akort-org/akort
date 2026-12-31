//! How many reply rows a change makes the engine compute, for the budget tests.

use std::cell::Cell;

thread_local! {
    static COMPUTED: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn computed() {
    COMPUTED.set(COMPUTED.get() + 1);
}

/// Rows computed since the last call; each one reads its text once.
pub(in crate::chat_view) fn take_computed() -> usize {
    COMPUTED.take()
}
