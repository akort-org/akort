//! Test-only, thread-local counts of the transcript rows an operation touched; every function is a no-op outside tests.

#[cfg(test)]
use std::cell::Cell;

/// Transcript rows touched on this thread since the last [`reset`].
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Work {
    pub rows_visited: u64,
    /// Index entries a `COUNT(*)` stepped over without returning them.
    pub rows_counted: u64,
    pub rows_decoded: u64,
}

#[cfg(test)]
thread_local! {
    static WORK: Cell<Work> = const {
        Cell::new(Work { rows_visited: 0, rows_counted: 0, rows_decoded: 0 })
    };
}

#[cfg(test)]
fn count(add: impl FnOnce(&mut Work)) {
    let mut work = WORK.get();
    add(&mut work);
    WORK.set(work);
}

#[cfg(test)]
pub(crate) fn reset() {
    WORK.set(Work::default());
}

/// Returns this thread's counts and resets them.
#[cfg(test)]
pub(crate) fn take() -> Work {
    WORK.take()
}

/// One transcript row reached by a table iterator, a scan or a SQL cursor.
#[inline]
pub(crate) fn visited() {
    #[cfg(test)]
    count(|work| work.rows_visited += 1);
}

/// `rows` index entries stepped over by one count.
#[inline]
#[cfg_attr(not(test), allow(unused_variables))]
pub(crate) fn counted(rows: u64) {
    #[cfg(test)]
    count(|work| work.rows_counted += rows);
}

/// One transcript row decoded from its stored bytes.
#[inline]
pub(crate) fn decoded() {
    #[cfg(test)]
    count(|work| work.rows_decoded += 1);
}
