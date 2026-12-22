//! The newest facts of every known thread, resident or not.

use std::borrow::Cow;
use std::sync::Arc;

use prost_types::Timestamp;

use super::chunk::RowKey;
use super::line::transcript_line;
use super::trie::PersistentMap;
use super::window::ThreadWindow;
use crate::v1::TranscriptItem;

type Key = (u64, Arc<String>);

/// What a thread last said and did; it shares the row of its latest line instead of copying the text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadSummary {
    latest_at: Option<Timestamp>,
    line: Option<(Key, Arc<TranscriptItem>)>,
    turn: Option<(Key, Arc<str>)>,
    newest: Option<Key>,
}

impl ThreadSummary {
    pub fn latest_at(&self) -> Option<Timestamp> {
        self.latest_at
    }

    pub fn latest_line(&self) -> Option<Cow<'_, str>> {
        transcript_line(&self.line.as_ref()?.1)
    }

    pub fn latest_turn_id(&self) -> Option<&str> {
        self.turn.as_ref().map(|(_, turn_id)| &**turn_id)
    }

    /// The ordinal and id of the newest known row.
    pub fn newest(&self) -> Option<(u64, &str)> {
        self.newest
            .as_ref()
            .map(|(ordinal, id)| (*ordinal, id.as_str()))
    }
}

/// Reads the summary of a loaded thread off its window's facts.
impl From<&ThreadWindow> for ThreadSummary {
    fn from(window: &ThreadWindow) -> Self {
        let key = |key: &RowKey| (key.ordinal, Arc::clone(&key.id));
        Self {
            latest_at: window.latest_at(),
            line: window
                .latest_line_row()
                .map(|(at, row)| (key(at), Arc::clone(row))),
            turn: window
                .latest_turn_row()
                .map(|(at, row)| (key(at), Arc::from(row.turn_id.as_str()))),
            newest: window
                .chunks()
                .last()
                .and_then(|chunk| chunk.keys().last())
                .map(key),
        }
    }
}

impl ThreadSummary {
    /// The row the latest line comes from.
    pub(crate) fn line_row(&self) -> Option<&Arc<TranscriptItem>> {
        self.line.as_ref().map(|(_, row)| row)
    }

    /// Reads the facts off the thread's window; a fact from a row that is not loaded stays if it is later than those.
    ///
    /// Rows after a window count only while it waits for a page, because only then it can miss them.
    pub(crate) fn follow(&mut self, window: &ThreadWindow) {
        let loaded = Self::from(window);
        let (oldest, newest) = (window.oldest_key(), window.newest_key());
        let waits = window.is_stale() && !window.is_provisional();
        let is_unloaded = |(ordinal, id): &Key| {
            let at = (*ordinal, id.as_str());
            oldest.is_some_and(|oldest| at < oldest)
                || waits && newest.is_some_and(|newest| at > newest)
        };
        let held_at = self.latest_at.filter(|_| oldest.is_some());
        self.latest_at = if waits {
            loaded
                .latest_at
                .into_iter()
                .chain(held_at)
                .max_by_key(stamp)
        } else {
            loaded.latest_at.or(held_at)
        };
        let held_line = self.line.take().filter(|(at, _)| is_unloaded(at));
        self.line = later(loaded.line, held_line);
        let held_turn = self.turn.take().filter(|(at, _)| is_unloaded(at));
        self.turn = later(loaded.turn, held_turn);
        let held_newest = self.newest.take().filter(is_unloaded);
        self.newest = loaded.newest.max(held_newest.filter(|_| waits));
    }

    /// Takes in a new or edited row of the thread, loaded or not.
    ///
    /// An edit that empties the latest line or turn clears it: only a window knows the one before.
    pub(crate) fn observe(&mut self, id: &Arc<String>, item: &Arc<TranscriptItem>) {
        let key = (item.ordinal, Arc::clone(id));
        self.latest_at = self
            .latest_at
            .into_iter()
            .chain(item.occurred_at)
            .max_by_key(stamp);
        let line = transcript_line(item).map(|_| Arc::clone(item));
        note(&mut self.line, &key, line);
        let turn = (!item.turn_id.is_empty()).then(|| Arc::from(item.turn_id.as_str()));
        note(&mut self.turn, &key, turn);
        self.newest = self.newest.take().max(Some(key));
    }
}

fn stamp(at: &Timestamp) -> (i64, i32) {
    (at.seconds, at.nanos)
}

fn later<T>(a: Option<(Key, T)>, b: Option<(Key, T)>) -> Option<(Key, T)> {
    let is_b = match (&a, &b) {
        (Some((a, _)), Some((b, _))) => b > a,
        (a, _) => a.is_none(),
    };
    if is_b { b } else { a }
}

/// Keeps the value of the later row; the same row replaces its own value, even with nothing.
fn note<T>(held: &mut Option<(Key, T)>, key: &Key, value: Option<T>) {
    match held {
        Some((at, _)) if &*at == key => *held = value.map(|value| (key.clone(), value)),
        Some((at, _)) if &*at > key => {}
        _ => {
            if let Some(value) = value {
                *held = Some((key.clone(), value));
            }
        }
    }
}

/// The summary of every known thread; one thread's update copies a bounded number of pointers.
///
/// Iteration order is stable but NOT sorted by thread id: sort where order matters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadSummaries(PersistentMap<ThreadSummary>);

impl ThreadSummaries {
    pub fn get(&self, thread_id: &str) -> Option<&ThreadSummary> {
        self.0.get(thread_id)
    }

    pub fn contains_key(&self, thread_id: &str) -> bool {
        self.0.contains_key(thread_id)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&String, &ThreadSummary)> {
        self.0.iter()
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &String> {
        self.0.keys()
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &ThreadSummary> {
        self.0.values()
    }
}

impl ThreadSummaries {
    pub(crate) fn insert(&mut self, thread_id: impl Into<Arc<String>>, summary: ThreadSummary) {
        self.0.insert(thread_id, summary);
    }

    /// Whether the thread was known.
    pub(crate) fn remove(&mut self, thread_id: &str) -> bool {
        self.0.remove(thread_id)
    }
}

impl FromIterator<(String, ThreadSummary)> for ThreadSummaries {
    fn from_iter<I: IntoIterator<Item = (String, ThreadSummary)>>(entries: I) -> Self {
        Self(entries.into_iter().collect())
    }
}
