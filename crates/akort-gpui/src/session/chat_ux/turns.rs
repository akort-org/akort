//! The turn each thread is on, read once per transcript change and trusted only while an interest keeps it current.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};

use akort_client::StoreSnapshot;

use super::super::interest_live_at_least;
use crate::v1;

type Transcript = BTreeMap<String, v1::TranscriptItem>;

#[cfg(test)]
thread_local! {
    /// Transcript items read while indexing turns.
    pub(crate) static TURN_ITEMS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The latest turn named in each thread; the weak source tells a changed transcript from the indexed one.
#[derive(Default)]
struct TurnIndex {
    source: Weak<Transcript>,
    latest: HashMap<String, String>,
}

impl TurnIndex {
    fn refresh(&mut self, transcript: &Arc<Transcript>) {
        if std::ptr::eq(self.source.as_ptr(), Arc::as_ptr(transcript)) {
            return;
        }
        let mut latest: HashMap<&str, &v1::TranscriptItem> = HashMap::new();
        for item in transcript.values() {
            #[cfg(test)]
            TURN_ITEMS_READ.with(|count| count.set(count.get() + 1));
            // An undelivered system notice names no turn and does not end the running one.
            if item.turn_id.is_empty() {
                continue;
            }
            let entry = latest.entry(&item.thread_id).or_insert(item);
            if item.ordinal >= entry.ordinal {
                *entry = item;
            }
        }
        self.latest = latest
            .into_iter()
            .map(|(thread_id, item)| (thread_id.to_owned(), item.turn_id.clone()))
            .collect();
        self.source = Arc::downgrade(transcript);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Coverage {
    thread_id: String,
    generation: u64,
}

#[derive(Default)]
pub(in crate::session) struct ThreadTurns {
    index: RefCell<TurnIndex>,
    /// Transcript interests by ID; one ID can move to another thread, which raises its generation.
    interests: RefCell<HashMap<String, Coverage>>,
}

impl ThreadTurns {
    pub(in crate::session) fn latest(
        &self,
        snapshot: &StoreSnapshot,
        thread_id: &str,
    ) -> Option<String> {
        let mut index = self.index.borrow_mut();
        index.refresh(&snapshot.transcript);
        index.latest.get(thread_id).cloned()
    }

    /// Records that `interest_id`, just opened on the store behind `opened`, follows `thread_id`.
    pub(in crate::session) fn cover(
        &self,
        opened: &StoreSnapshot,
        interest_id: &str,
        thread_id: &str,
    ) {
        let generation = opened.interest(interest_id).map_or(0, |i| i.generation);
        self.interests.borrow_mut().insert(
            interest_id.to_owned(),
            Coverage {
                thread_id: thread_id.to_owned(),
                generation,
            },
        );
    }

    pub(in crate::session) fn uncover(&self, interest_id: &str) {
        self.interests.borrow_mut().remove(interest_id);
    }

    /// Whether a live interest keeps the transcript of `thread_id` current in `snapshot`.
    pub(in crate::session) fn is_current(&self, snapshot: &StoreSnapshot, thread_id: &str) -> bool {
        self.interests.borrow().iter().any(|(id, coverage)| {
            coverage.thread_id == thread_id
                && interest_live_at_least(snapshot, id, coverage.generation)
        })
    }

    #[cfg(test)]
    pub(super) fn covering(&self, thread_id: &str) -> Vec<String> {
        let interests = self.interests.borrow();
        let mut ids: Vec<String> = interests
            .iter()
            .filter(|(_, coverage)| coverage.thread_id == thread_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }
}
