//! One thread's loaded messages.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use prost_types::Timestamp;

use super::chunk::{RowKey, TranscriptChunk};
use super::counters;
use super::line::transcript_line;
use super::older::OlderState;
use super::trie::PersistentMap;
use crate::v1::TranscriptItem;

/// Which load a window's rows come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub(crate) epoch: Option<Arc<str>>,
    pub(crate) generation: u64,
}

/// Folded from the chunk summaries after each change; places are (chunk, offset).
#[derive(Clone, Debug, Default)]
struct Facts {
    latest_at: Option<(i64, i32)>,
    turn: Option<(usize, usize)>,
    line: Option<(usize, usize)>,
    handoff: Option<(usize, usize)>,
    tools: usize,
    bytes: usize,
}

/// One contiguous run of a thread's messages, ending at the newest known one, in (ordinal, id) order.
///
/// A clone copies one pointer per chunk; a change to the clone then copies only the chunk it touches.
/// Equality compares rows, older state and staleness, not how the rows are cut into chunks.
#[derive(Default)]
pub struct ThreadWindow {
    pub(super) chunks: Vec<Arc<TranscriptChunk>>,
    /// The index of the first row of each chunk.
    starts: Vec<usize>,
    /// The ordinal of each row by id.
    pub(super) ordinals: PersistentMap<u64>,
    pub(super) older: OlderState,
    pub(super) stale: bool,
    pub(super) coverage: Coverage,
    facts: Facts,
}

impl ThreadWindow {
    pub fn len(&self) -> usize {
        self.ordinals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ordinals.is_empty()
    }

    pub fn rows(&self) -> impl DoubleEndedIterator<Item = &Arc<TranscriptItem>> {
        self.entries().map(|(_, row)| row)
    }

    /// The id of each row, in row order.
    pub fn ids(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.chunks.iter().flat_map(|chunk| chunk.ids())
    }

    pub fn row(&self, index: usize) -> Option<&Arc<TranscriptItem>> {
        let (chunk, at) = self.place(index)?;
        self.chunks[chunk].rows().get(at)
    }

    pub fn id(&self, index: usize) -> Option<&String> {
        self.id_at(index).map(|id| &**id)
    }

    /// The index of a loaded row, without reading any row.
    pub fn index_of(&self, item_id: &str) -> Option<usize> {
        let (chunk, at) = self.locate(item_id)?;
        Some(self.starts[chunk] + at)
    }

    pub fn chunks(&self) -> &[Arc<TranscriptChunk>] {
        &self.chunks
    }

    pub fn older(&self) -> &OlderState {
        &self.older
    }

    /// The rows come from an earlier load and a refresh is due.
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    /// The latest time any row names, which need not be the last row's.
    pub fn latest_at(&self) -> Option<Timestamp> {
        let (seconds, nanos) = self.facts.latest_at?;
        Some(Timestamp { seconds, nanos })
    }

    /// The turn of the last row that names one.
    pub fn latest_turn_id(&self) -> Option<&str> {
        let (_, row) = self.at(self.facts.turn?);
        Some(&row.turn_id)
    }

    /// The last row that has a user-facing line, as that line.
    pub fn latest_line(&self) -> Option<Cow<'_, str>> {
        let (_, row) = self.at(self.facts.line?);
        transcript_line(row)
    }

    /// The id and row of the last handoff.
    pub fn latest_handoff(&self) -> Option<(&String, &Arc<TranscriptItem>)> {
        let (key, row) = self.at(self.facts.handoff?);
        Some((&key.id, row))
    }

    pub fn tool_count(&self) -> usize {
        self.facts.tools
    }

    /// The protobuf size of all rows together.
    pub fn encoded_bytes(&self) -> usize {
        self.facts.bytes
    }

    pub(super) fn latest_turn_row(&self) -> Option<(&RowKey, &Arc<TranscriptItem>)> {
        self.facts.turn.map(|place| self.at(place))
    }

    pub(super) fn latest_line_row(&self) -> Option<(&RowKey, &Arc<TranscriptItem>)> {
        self.facts.line.map(|place| self.at(place))
    }

    pub(super) fn entries(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&Arc<String>, &Arc<TranscriptItem>)> {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.keys().iter().map(|key| &key.id).zip(chunk.rows()))
            .inspect(|_| counters::rows_visited(1))
    }

    pub(super) fn entry_hashed(
        &self,
        hash: u64,
        id: &str,
    ) -> Option<(&RowKey, &Arc<TranscriptItem>)> {
        let ordinal = *self.ordinals.get_hashed(hash, id)?;
        Some(self.at(self.locate_key((ordinal, id))))
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Arc<TranscriptItem>> {
        let (_, row) = self.at(self.locate(id)?);
        Some(row)
    }

    pub(crate) fn oldest_key(&self) -> Option<(u64, &str)> {
        self.chunks.first()?.keys().first().map(RowKey::sort)
    }

    pub(crate) fn newest_key(&self) -> Option<(u64, &str)> {
        self.chunks.last()?.keys().last().map(RowKey::sort)
    }

    pub(super) fn id_at(&self, index: usize) -> Option<&Arc<String>> {
        let (chunk, at) = self.place(index)?;
        self.chunks[chunk].keys().get(at).map(|key| &key.id)
    }

    /// The index of the row with this key, or the one it would get.
    pub(super) fn search(&self, sort: (u64, &str)) -> Result<usize, usize> {
        let chunk = self.chunk_for(sort);
        let Some(held) = self.chunks.get(chunk) else {
            return Err(self.len());
        };
        let start = self.starts[chunk];
        held.search(sort)
            .map(|at| start + at)
            .map_err(|at| start + at)
    }

    /// Nothing is loaded and nothing is known, so the thread need not stay resident.
    pub(crate) fn is_blank(&self) -> bool {
        self.is_empty()
            && !self.stale
            && self.older == OlderState::default()
            && self.coverage == Coverage::default()
    }

    fn at(&self, (chunk, at): (usize, usize)) -> (&RowKey, &Arc<TranscriptItem>) {
        let chunk = &self.chunks[chunk];
        (&chunk.keys()[at], &chunk.rows()[at])
    }

    /// The chunk and offset of a row index.
    pub(super) fn place(&self, index: usize) -> Option<(usize, usize)> {
        let chunk = self.starts.partition_point(|start| *start <= index);
        let chunk = chunk.checked_sub(1)?;
        Some((chunk, index - self.starts[chunk]))
    }

    pub(super) fn locate(&self, id: &str) -> Option<(usize, usize)> {
        let ordinal = *self.ordinals.get(id)?;
        Some(self.locate_key((ordinal, id)))
    }

    fn locate_key(&self, sort: (u64, &str)) -> (usize, usize) {
        let chunk = self.chunk_for(sort);
        let at = self.chunks[chunk]
            .search(sort)
            .expect("an indexed row is in the chunk its key falls in");
        (chunk, at)
    }

    /// The first chunk that ends at or after the key.
    pub(super) fn chunk_for(&self, sort: (u64, &str)) -> usize {
        self.chunks
            .partition_point(|chunk| chunk.keys().last().is_some_and(|last| last.sort() < sort))
    }

    /// Rebuilds what is derived from the chunks, reading their summaries only.
    pub(super) fn refresh(&mut self) {
        let mut facts = Facts::default();
        let mut start = 0;
        self.starts.clear();
        for (ix, chunk) in self.chunks.iter().enumerate() {
            self.starts.push(start);
            start += chunk.len();
            let summary = chunk.facts();
            facts.latest_at = facts.latest_at.max(summary.latest_at);
            facts.turn = summary.turn.map(|at| (ix, at)).or(facts.turn);
            facts.line = summary.line.map(|at| (ix, at)).or(facts.line);
            facts.handoff = summary.handoff.map(|at| (ix, at)).or(facts.handoff);
            facts.tools += summary.tools;
            facts.bytes += summary.bytes;
        }
        debug_assert_eq!(start, self.ordinals.len());
        self.facts = facts;
    }
}

impl Clone for ThreadWindow {
    fn clone(&self) -> Self {
        counters::spine_pointers_cloned(self.chunks.len());
        Self {
            chunks: self.chunks.clone(),
            starts: self.starts.clone(),
            ordinals: self.ordinals.clone(),
            older: self.older.clone(),
            stale: self.stale,
            coverage: self.coverage.clone(),
            facts: self.facts.clone(),
        }
    }
}

impl fmt::Debug for ThreadWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Rows<'a>(&'a ThreadWindow);
        impl fmt::Debug for Rows<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_map().entries(self.0.entries()).finish()
            }
        }
        f.debug_struct("ThreadWindow")
            .field("rows", &Rows(self))
            .field("older", &self.older)
            .field("stale", &self.stale)
            .field("coverage", &self.coverage)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ThreadWindow {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self.stale == other.stale
            && self.older == other.older
            && self
                .entries()
                .zip(other.entries())
                .all(|((id, row), (other_id, other_row))| {
                    id == other_id && (Arc::ptr_eq(row, other_row) || row == other_row)
                })
    }
}
