//! Size of what a change makes the row map copy, for the budget tests.

use std::cell::Cell;

thread_local! {
    static SPARSE_ENTRIES: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn sparse_built(entries: usize) {
    SPARSE_ENTRIES.with(|count| count.set(count.get() + entries));
}

/// Entries built since the last call.
pub(super) fn take_sparse_built() -> usize {
    SPARSE_ENTRIES.take()
}
