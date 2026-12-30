//! Test support: one check that runs after every transaction the writer commits.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::OnceLock;

use super::Tx;

/// Everything wrong with the committed state, one stable line per fault.
pub type CommitCheck = fn(&Tx) -> BTreeSet<String>;

static CHECK: OnceLock<CommitCheck> = OnceLock::new();

thread_local! {
    /// The faults this writer thread already reported, so each transaction answers only for its own.
    static KNOWN: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
}

thread_local! {
    static SILENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Called inside a transaction that changes, on purpose and by hand, something no event announces: what it leaves
/// behind is noted, not reported.
pub fn expect_silent_change() {
    SILENT.set(true);
}

/// Installs `check` for every writer of this process; the first one stays.
pub fn install(check: CommitCheck) {
    let _ = CHECK.set(check);
}

pub(super) fn installed() -> Option<CommitCheck> {
    CHECK.get().copied()
}

/// Panics on the writer thread when the transaction `what` left a fault behind.
pub(super) fn report(what: &str, found: BTreeSet<String>) {
    let new: Vec<String> = KNOWN.with_borrow_mut(|known| {
        let new = found.difference(known).cloned().collect();
        *known = found;
        new
    });
    if SILENT.take() {
        return;
    }
    assert!(new.is_empty(), "commit check failed after {what}: {new:#?}");
}
