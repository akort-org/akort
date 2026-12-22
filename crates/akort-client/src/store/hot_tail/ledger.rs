//! What the unpinned windows add up to and which of them goes first, without a look at the windows.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::store::{MAX_TAILS, MAX_TAILS_BYTES};

/// Why a tail is worth keeping; the least goes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Worth {
    /// Live rows only, and nobody has looked at the thread.
    Overheard,
    Prefetched,
    Visited,
}

#[derive(Debug, Default)]
struct Entry {
    was_visited: bool,
    /// `None` while the thread is pinned.
    tail: Option<Tail>,
}

#[derive(Clone, Copy, Debug)]
struct Tail {
    bytes: usize,
    worth: Worth,
    /// The time of the last visit, or of the last change of a thread nobody has visited.
    used: u64,
}

/// The books on all resident windows; totals cover the unpinned ones.
#[derive(Debug, Default)]
pub(in crate::store) struct HotTails {
    entries: BTreeMap<Arc<str>, Entry>,
    /// The unpinned threads, the one to evict first in front.
    order: BTreeSet<(Worth, u64, Arc<str>)>,
    bytes: usize,
    clock: u64,
    /// Threads to look at although their rows may not have changed, and whether they were visited.
    due: BTreeMap<Arc<str>, bool>,
}

impl HotTails {
    /// Counts as a visit now; say it when a pin or an interest lets go of the thread.
    pub(in crate::store) fn visit(&mut self, thread_id: &str) {
        self.due.insert(Arc::from(thread_id), true);
    }

    pub(in crate::store) fn recheck(&mut self, thread_id: &str) {
        self.due.entry(Arc::from(thread_id)).or_insert(false);
    }

    /// The threads to look at, with `true` for the visited ones.
    pub(super) fn take_due(&mut self) -> BTreeMap<Arc<str>, bool> {
        std::mem::take(&mut self.due)
    }

    pub(super) fn is_held(&self, thread_id: &str) -> bool {
        let entry = self.entries.get(thread_id);
        entry.is_some_and(|entry| entry.tail.is_none())
    }

    pub(super) fn forget(&mut self, thread_id: &str) {
        self.uncount(thread_id);
        self.entries.remove(thread_id);
    }

    /// Takes a pinned thread out of the totals.
    pub(super) fn hold(&mut self, thread_id: &str) {
        self.uncount(thread_id);
        let entry = self.entries.entry(Arc::from(thread_id)).or_default();
        entry.was_visited = true;
    }

    /// Enters the size of an unpinned window; `is_visit` when somebody has just left it.
    pub(super) fn keep(
        &mut self,
        thread_id: &str,
        bytes: usize,
        is_visit: bool,
        is_overheard: bool,
    ) {
        let last = self.uncount(thread_id);
        self.clock += 1;
        let thread_id: Arc<str> = Arc::from(thread_id);
        let entry = self.entries.entry(Arc::clone(&thread_id)).or_default();
        entry.was_visited |= is_visit;
        let worth = match (entry.was_visited, is_overheard) {
            (true, _) => Worth::Visited,
            (false, true) => Worth::Overheard,
            (false, false) => Worth::Prefetched,
        };
        let used = match last {
            Some(last) if worth == Worth::Visited && !is_visit => last.used,
            _ => self.clock,
        };
        entry.tail = Some(Tail { bytes, worth, used });
        self.bytes += bytes;
        self.order.insert((worth, used, thread_id));
    }

    fn uncount(&mut self, thread_id: &str) -> Option<Tail> {
        let (thread_id, _) = self.entries.get_key_value(thread_id)?;
        let thread_id = Arc::clone(thread_id);
        let tail = self.entries.get_mut(&thread_id)?.tail.take()?;
        self.bytes -= tail.bytes;
        self.order.remove(&(tail.worth, tail.used, thread_id));
        Some(tail)
    }

    /// The bound that is broken, if one is.
    pub(super) fn broken_bound(&self) -> Option<&'static str> {
        if self.order.len() > MAX_TAILS {
            Some("threads")
        } else if self.bytes > MAX_TAILS_BYTES {
            Some("bytes")
        } else {
            None
        }
    }

    pub(super) fn first_to_go(&self) -> Option<Arc<str>> {
        self.order.first().map(|(.., thread_id)| thread_id.clone())
    }

    /// Whether another thread that nobody has visited would stay; visited ones never give way to it.
    pub(in crate::store) fn has_room_for_unvisited(&self) -> bool {
        let is_visited = |entry: &&(Worth, u64, Arc<str>)| entry.0 == Worth::Visited;
        self.order.iter().rev().take_while(is_visited).count() < MAX_TAILS
    }

    /// The number of unpinned threads and their bytes.
    #[cfg(test)]
    pub(in crate::store) fn totals(&self) -> (usize, usize) {
        (self.order.len(), self.bytes)
    }
}
