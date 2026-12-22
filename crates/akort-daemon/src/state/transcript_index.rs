//! The transcript table with an exact `thread_id -> (ordinal, id)` secondary index.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, Deref};

use akort_proto::v1;

pub use crate::transcript::ThreadKey;

/// Transcript rows with an eagerly maintained per-thread order; reads go through `Deref`, writes only through `insert` and `remove`.
#[derive(Debug, Default, Clone)]
pub struct IndexedTranscriptTable {
    rows: BTreeMap<String, v1::TranscriptItem>,
    by_thread: BTreeMap<String, BTreeSet<ThreadKey>>,
}

impl Deref for IndexedTranscriptTable {
    type Target = BTreeMap<String, v1::TranscriptItem>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl IndexedTranscriptTable {
    pub fn insert(&mut self, key: String, value: v1::TranscriptItem) -> Option<v1::TranscriptItem> {
        let (thread_id, ordinal) = (value.thread_id.clone(), value.ordinal);
        let previous = self.rows.insert(key.clone(), value);
        if let Some(old) = &previous {
            if old.thread_id == thread_id && old.ordinal == ordinal {
                return previous;
            }
            self.unindex(&old.thread_id, (old.ordinal, key.clone()));
        }
        self.by_thread
            .entry(thread_id)
            .or_default()
            .insert((ordinal, key));
        previous
    }

    pub fn remove(&mut self, key: &str) -> Option<v1::TranscriptItem> {
        let previous = self.rows.remove(key)?;
        self.unindex(&previous.thread_id, (previous.ordinal, key.to_owned()));
        Some(previous)
    }

    fn unindex(&mut self, thread_id: &str, entry: ThreadKey) {
        let empty = self.by_thread.get_mut(thread_id).is_some_and(|keys| {
            keys.remove(&entry);
            keys.is_empty()
        });
        if empty {
            self.by_thread.remove(thread_id);
        }
    }

    /// Highest ordinal in the thread, or `0` when it has no rows.
    pub fn max_ordinal(&self, thread_id: &str) -> u64 {
        self.by_thread
            .get(thread_id)
            .and_then(BTreeSet::last)
            .map_or(0, |(ordinal, _)| *ordinal)
    }

    pub fn thread_len(&self, thread_id: &str) -> usize {
        self.by_thread.get(thread_id).map_or(0, BTreeSet::len)
    }

    pub(crate) fn threads(&self) -> &BTreeMap<String, BTreeSet<ThreadKey>> {
        &self.by_thread
    }

    pub(crate) fn thread_keys(&self, thread_id: &str) -> Option<&BTreeSet<ThreadKey>> {
        self.by_thread.get(thread_id)
    }

    /// The thread's rows in `(ordinal, id)` order.
    pub fn thread_rows(
        &self,
        thread_id: &str,
    ) -> impl DoubleEndedIterator<Item = &v1::TranscriptItem> {
        self.thread_range(thread_id, (Bound::Unbounded, Bound::Unbounded))
    }

    /// The thread's rows within `range`, each looked up only when the iterator reaches it.
    pub fn thread_range(
        &self,
        thread_id: &str,
        range: (Bound<ThreadKey>, Bound<ThreadKey>),
    ) -> impl DoubleEndedIterator<Item = &v1::TranscriptItem> {
        self.by_thread
            .get(thread_id)
            .into_iter()
            .flat_map(move |keys| keys.range(range.clone()))
            .map(|(_, id)| {
                crate::transcript_work::visited();
                &self.rows[id]
            })
    }
}

#[cfg(test)]
pub(crate) mod tests;
