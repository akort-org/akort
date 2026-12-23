//! A bounded run of transcript rows.

use std::sync::Arc;

use prost::Message;

use super::{counters, line::transcript_line};
use crate::v1::{TranscriptItem, transcript_item::Body};

pub(super) const MAX_ROWS: usize = 64;

/// The place of a row in its thread; the map key is the id, because `item.ref` may be empty.
#[derive(Clone, Debug)]
pub(super) struct RowKey {
    pub(super) ordinal: u64,
    pub(super) id: Arc<String>,
    pub(super) bytes: usize,
}

impl RowKey {
    pub(super) fn sort(&self) -> (u64, &str) {
        (self.ordinal, &self.id)
    }
}

pub(super) struct Row {
    pub(super) key: RowKey,
    pub(super) item: Arc<TranscriptItem>,
}

impl Row {
    pub(super) fn new(id: Arc<String>, item: Arc<TranscriptItem>) -> Self {
        let key = RowKey {
            ordinal: item.ordinal,
            id,
            bytes: item.encoded_len(),
        };
        Self { key, item }
    }
}

/// What a chunk says about its thread; positions are offsets in the chunk.
#[derive(Clone, Debug, Default)]
pub(super) struct ChunkFacts {
    pub(super) latest_at: Option<(i64, i32)>,
    pub(super) turn: Option<usize>,
    pub(super) line: Option<usize>,
    pub(super) handoff: Option<usize>,
    pub(super) tools: usize,
    pub(super) bytes: usize,
}

/// At most 64 rows in (ordinal, id) order, immutable once a snapshot shares them.
#[derive(Debug)]
pub struct TranscriptChunk {
    rows: Vec<Arc<TranscriptItem>>,
    keys: Vec<RowKey>,
    facts: ChunkFacts,
}

impl Clone for TranscriptChunk {
    fn clone(&self) -> Self {
        counters::row_pointers_cloned(self.rows.len());
        Self {
            rows: self.rows.clone(),
            keys: self.keys.clone(),
            facts: self.facts.clone(),
        }
    }
}

impl TranscriptChunk {
    pub fn rows(&self) -> &[Arc<TranscriptItem>] {
        &self.rows
    }

    /// The id of each row, in row order.
    pub fn ids(&self) -> impl DoubleEndedIterator<Item = &String> + ExactSizeIterator {
        self.keys.iter().map(|key| &*key.id)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The protobuf size of all rows together.
    pub fn encoded_bytes(&self) -> usize {
        self.facts.bytes
    }

    pub(super) fn facts(&self) -> &ChunkFacts {
        &self.facts
    }

    pub(super) fn keys(&self) -> &[RowKey] {
        &self.keys
    }

    pub(super) fn search(&self, sort: (u64, &str)) -> Result<usize, usize> {
        self.keys.binary_search_by(|key| key.sort().cmp(&sort))
    }

    /// Spreads sorted rows over as few chunks as possible, evenly, so none is left tiny.
    pub(super) fn pack(rows: Vec<Row>) -> Vec<Arc<Self>> {
        let count = rows.len().div_ceil(MAX_ROWS);
        let total = rows.len();
        let mut rows = rows.into_iter();
        (0..count)
            .map(|ix| {
                let size = total / count + usize::from(ix < total % count);
                let mut chunk = Self {
                    rows: Vec::with_capacity(size),
                    keys: Vec::with_capacity(size),
                    facts: ChunkFacts::default(),
                };
                chunk.extend(rows.by_ref().take(size));
                chunk.refresh();
                Arc::new(chunk)
            })
            .collect()
    }

    /// Changes a chunk, copying it first when it is shared, and rebuilds its facts once.
    pub(super) fn edit<R>(chunk: &mut Arc<Self>, change: impl FnOnce(&mut Self) -> R) -> R {
        let chunk = Arc::make_mut(chunk);
        let result = change(chunk);
        chunk.refresh();
        result
    }

    pub(super) fn extend(&mut self, rows: impl IntoIterator<Item = Row>) {
        for Row { key, item } in rows {
            self.rows.push(item);
            self.keys.push(key);
        }
    }

    pub(super) fn insert(&mut self, at: usize, row: Row) {
        self.rows.insert(at, row.item);
        self.keys.insert(at, row.key);
    }

    pub(super) fn replace(&mut self, at: usize, row: Row) -> Arc<TranscriptItem> {
        self.keys[at] = row.key;
        std::mem::replace(&mut self.rows[at], row.item)
    }

    pub(super) fn remove(&mut self, at: usize) -> Arc<TranscriptItem> {
        self.keys.remove(at);
        self.rows.remove(at)
    }

    pub(super) fn drop_front(&mut self, count: usize) {
        self.rows.drain(..count);
        self.keys.drain(..count);
    }

    pub(super) fn split_off(&mut self, at: usize) -> Self {
        let mut tail = Self {
            rows: self.rows.split_off(at),
            keys: self.keys.split_off(at),
            facts: ChunkFacts::default(),
        };
        tail.refresh();
        tail
    }

    pub(super) fn absorb(&mut self, next: Self) {
        self.rows.extend(next.rows);
        self.keys.extend(next.keys);
    }

    fn refresh(&mut self) {
        counters::rows_visited(self.rows.len());
        let last = |test: fn(&TranscriptItem) -> bool| self.rows.iter().rposition(|row| test(row));
        self.facts = ChunkFacts {
            latest_at: self
                .rows
                .iter()
                .filter_map(|row| row.occurred_at.map(|at| (at.seconds, at.nanos)))
                .max(),
            turn: last(|row| !row.turn_id.is_empty()),
            line: last(|row| transcript_line(row).is_some()),
            handoff: last(|row| matches!(row.body, Some(Body::Handoff(_)))),
            tools: self
                .rows
                .iter()
                .filter(|row| matches!(row.body, Some(Body::Tool(_))))
                .count(),
            bytes: self.keys.iter().map(|key| key.bytes).sum(),
        };
    }
}
