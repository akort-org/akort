//! Deterministic work counters for budget tests; every hook is an empty function in a normal build.

#[cfg(any(test, feature = "test-support"))]
pub use enabled::{Counters, measure};

#[cfg(any(test, feature = "test-support"))]
mod enabled {
    use std::cell::Cell;

    /// Work done by the transcript types on this thread.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Counters {
        /// Row `Arc`s copied while cloning chunks.
        pub row_pointers_cloned: usize,
        /// Rows read one after another, by iteration, fact rebuilds or `diff`.
        pub rows_visited: usize,
        /// Transcript items deep-copied.
        pub bodies_cloned: usize,
        /// Slots copied while cloning trie nodes.
        pub trie_entries_cloned: usize,
        /// Chunk and window `Arc`s copied while cloning a window or the thread map.
        pub spine_pointers_cloned: usize,
    }

    thread_local! {
        static COUNTERS: Cell<Counters> = const { Cell::new(Counters {
            row_pointers_cloned: 0,
            rows_visited: 0,
            bodies_cloned: 0,
            trie_entries_cloned: 0,
            spine_pointers_cloned: 0,
        }) };
    }

    pub(super) fn bump(add: impl FnOnce(&mut Counters)) {
        COUNTERS.with(|cell| {
            let mut counters = cell.get();
            add(&mut counters);
            cell.set(counters);
        });
    }

    /// Runs `work` and returns its result with what it cost on this thread; calls do not nest.
    pub fn measure<T>(work: impl FnOnce() -> T) -> (T, Counters) {
        COUNTERS.with(|cell| cell.set(Counters::default()));
        let result = work();
        (result, COUNTERS.with(Cell::get))
    }
}

macro_rules! hook {
    ($name:ident) => {
        #[inline]
        pub(super) fn $name(count: usize) {
            #[cfg(any(test, feature = "test-support"))]
            enabled::bump(|counters| counters.$name += count);
            #[cfg(not(any(test, feature = "test-support")))]
            let _ = count;
        }
    };
}

hook!(row_pointers_cloned);
hook!(rows_visited);
hook!(bodies_cloned);
hook!(trie_entries_cloned);
hook!(spine_pointers_cloned);
