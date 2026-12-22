//! Changes to a window; each copies only the chunks it touches and refreshes the summaries once.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::chunk::{MAX_ROWS, Row, TranscriptChunk};
use super::older::OlderState;
use super::window::{Coverage, ThreadWindow};
use crate::v1::TranscriptItem;

/// Neighbours that fit in this many rows become one chunk, so any two neighbours together hold more.
pub(super) const MERGE_ROWS: usize = MAX_ROWS / 2;

type IdRow = (Arc<String>, Arc<TranscriptItem>);

impl ThreadWindow {
    /// Builds a window at once; of two rows with one id the later wins.
    pub(crate) fn from_rows(rows: impl IntoIterator<Item = IdRow>) -> Self {
        let mut window = Self::default();
        window.fill(sorted_unique(rows));
        window
    }

    /// Adds or replaces one row and returns the row it replaced; an equal row changes nothing.
    pub(crate) fn upsert(
        &mut self,
        id: Arc<String>,
        item: Arc<TranscriptItem>,
    ) -> Option<Arc<TranscriptItem>> {
        let previous = self.put(id, item);
        self.refresh();
        previous
    }

    /// Removes one row; a miss copies nothing.
    pub(crate) fn remove(&mut self, id: &str) -> Option<Arc<TranscriptItem>> {
        let removed = self.take(id)?;
        self.refresh();
        Some(removed)
    }

    pub(super) fn remove_all<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        for id in ids {
            self.take(id);
        }
        self.refresh();
    }

    fn fill(&mut self, rows: Vec<Row>) {
        self.ordinals = rows
            .iter()
            .map(|row| (Arc::clone(&row.key.id), row.key.ordinal))
            .collect();
        self.chunks = TranscriptChunk::pack(rows);
        self.refresh();
    }

    fn put(&mut self, id: Arc<String>, item: Arc<TranscriptItem>) -> Option<Arc<TranscriptItem>> {
        let mut row = Row::new(id, item);
        let Some((chunk, at)) = self.locate(&row.key.id) else {
            self.place_new(row);
            return None;
        };
        let held = &self.chunks[chunk];
        let (held_key, held_item) = (&held.keys()[at], &held.rows()[at]);
        if *held_item == row.item {
            return Some(Arc::clone(held_item));
        }
        row.key.id = Arc::clone(&held_key.id);
        if held_key.ordinal == row.key.ordinal {
            return Some(TranscriptChunk::edit(&mut self.chunks[chunk], |chunk| {
                chunk.replace(at, row)
            }));
        }
        let previous = self.detach(chunk, at);
        self.place_new(row);
        Some(previous)
    }

    fn take(&mut self, id: &str) -> Option<Arc<TranscriptItem>> {
        let (chunk, at) = self.locate(id)?;
        self.ordinals.remove(id);
        Some(self.detach(chunk, at))
    }

    /// Indexes a row and puts it where it belongs; the chunks must not hold its id.
    fn place_new(&mut self, row: Row) {
        self.ordinals
            .insert(Arc::clone(&row.key.id), row.key.ordinal);
        let has_room = |chunk: &Arc<TranscriptChunk>| chunk.len() < MAX_ROWS;
        let mut ix = self.chunk_for(row.key.sort());
        let mut at = self.chunks.get(ix).map_or(0, |chunk| {
            chunk.search(row.key.sort()).unwrap_or_else(|gap| gap)
        });
        if at == 0 && ix > 0 && has_room(&self.chunks[ix - 1]) {
            ix -= 1;
            at = self.chunks[ix].len();
        } else if ix == self.chunks.len() || ix == 0 && at == 0 && !has_room(&self.chunks[0]) {
            let alone = TranscriptChunk::pack(vec![row]);
            self.chunks.splice(ix..ix, alone);
            return;
        } else if !has_room(&self.chunks[ix]) {
            let half = MAX_ROWS / 2;
            let tail = TranscriptChunk::edit(&mut self.chunks[ix], |chunk| chunk.split_off(half));
            self.chunks.insert(ix + 1, Arc::new(tail));
            if at > half {
                (ix, at) = (ix + 1, at - half);
            }
        }
        TranscriptChunk::edit(&mut self.chunks[ix], |chunk| chunk.insert(at, row));
    }

    /// Takes a row out of its chunk; the index is left to the caller.
    fn detach(&mut self, ix: usize, at: usize) -> Arc<TranscriptItem> {
        if self.chunks[ix].len() == 1 {
            let removed = Arc::clone(&self.chunks[ix].rows()[at]);
            self.chunks.remove(ix);
            self.settle(ix);
            return removed;
        }
        let removed = TranscriptChunk::edit(&mut self.chunks[ix], |chunk| chunk.remove(at));
        self.settle(ix);
        removed
    }

    /// Joins the chunk with its neighbours while they fit in half a chunk.
    fn settle(&mut self, around: usize) {
        let mut ix = around.saturating_sub(1);
        while ix <= around && ix + 1 < self.chunks.len() {
            if self.chunks[ix].len() + self.chunks[ix + 1].len() > MERGE_ROWS {
                ix += 1;
                continue;
            }
            let next = Arc::unwrap_or_clone(self.chunks.remove(ix + 1));
            TranscriptChunk::edit(&mut self.chunks[ix], |chunk| chunk.absorb(next));
        }
    }

    /// Drops the oldest rows; the page token named the dropped edge, so it goes too.
    fn drop_front(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let (whole, rest) = self
            .place(count)
            .filter(|_| count < self.len())
            .unwrap_or((self.chunks.len(), 0));
        for chunk in self.chunks.drain(..whole) {
            for key in chunk.keys() {
                self.ordinals.remove(&key.id);
            }
        }
        if rest > 0 {
            for key in &self.chunks[0].keys()[..rest] {
                self.ordinals.remove(&key.id);
            }
            TranscriptChunk::edit(&mut self.chunks[0], |chunk| chunk.drop_front(rest));
        }
        self.settle(0);
        self.older = OlderState {
            has_more: true,
            ..OlderState::default()
        };
        self.refresh();
    }
}

impl ThreadWindow {
    /// Merges a page of rows, whose copies win over the held ones; equal rows stay as they are.
    pub(crate) fn install(&mut self, page: impl IntoIterator<Item = IdRow>) {
        let mut fresh = Vec::new();
        for (id, item) in page {
            if self.ordinals.contains_key(&id) {
                self.put(id, item);
            } else {
                fresh.push((id, item));
            }
        }
        let mut older = sorted_unique(fresh);
        let mut newer = Vec::new();
        let first = self.chunks.first().and_then(|chunk| chunk.keys().first());
        let last = self.chunks.last().and_then(|chunk| chunk.keys().last());
        if let (Some(first), Some(last)) = (first, last) {
            newer = older.split_off(older.partition_point(|row| row.key.sort() < last.sort()));
            let between = older.partition_point(|row| row.key.sort() < first.sort());
            for row in older.split_off(between) {
                self.place_new(row);
            }
        }
        self.append(newer);
        self.prepend(older);
        self.refresh();
    }

    /// Replaces every row; a row equal to a held one keeps its pointer, so `diff` sees it as unchanged.
    pub(crate) fn replace_all(&mut self, rows: impl IntoIterator<Item = IdRow>) {
        let mut rows = sorted_unique(rows);
        for row in &mut rows {
            if let Some((chunk, at)) = self.locate(&row.key.id) {
                let held = &self.chunks[chunk].rows()[at];
                if *held == row.item {
                    row.item = Arc::clone(held);
                }
            }
        }
        self.fill(rows);
    }

    pub(crate) fn older_mut(&mut self) -> &mut OlderState {
        &mut self.older
    }

    pub(crate) fn set_stale(&mut self, stale: bool) {
        self.stale = stale;
    }

    pub(crate) fn coverage(&self) -> &Coverage {
        &self.coverage
    }

    pub(crate) fn set_coverage(&mut self, coverage: Coverage) {
        self.coverage = coverage;
    }

    fn append(&mut self, mut rows: Vec<Row>) {
        self.index(&rows);
        if let Some(last) = self.chunks.last_mut()
            && last.len() < MAX_ROWS
            && !rows.is_empty()
        {
            let room = (MAX_ROWS - last.len()).min(rows.len());
            TranscriptChunk::edit(last, |chunk| chunk.extend(rows.drain(..room)));
        }
        self.chunks.extend(TranscriptChunk::pack(rows));
    }

    /// Puts rows in front in chunks of their own; a held chunk is copied only to absorb a tiny one.
    fn prepend(&mut self, rows: Vec<Row>) {
        self.index(&rows);
        let chunks = TranscriptChunk::pack(rows);
        let added = chunks.len();
        self.chunks.splice(..0, chunks);
        self.settle(added);
    }

    fn index(&mut self, rows: &[Row]) {
        for row in rows {
            self.ordinals
                .insert(Arc::clone(&row.key.id), row.key.ordinal);
        }
    }
}

impl ThreadWindow {
    /// Keeps the newest `rows` rows and returns how many it dropped.
    ///
    /// Dropped rows are older messages, so `older` becomes "has more" with no token, load or error.
    /// An older page in flight is out of date after this: raise the coverage generation with it.
    pub(crate) fn trim_front_to(&mut self, rows: usize) -> usize {
        let count = self.len().saturating_sub(rows);
        self.drop_front(count);
        count
    }

    /// Drops the oldest chunk, like `trim_front_to` but without copying a row pointer.
    #[cfg(test)]
    pub(crate) fn drop_front_chunk(&mut self) -> usize {
        let count = self.chunks.first().map_or(0, |chunk| chunk.len());
        self.drop_front(count);
        count
    }

    /// How many of the oldest rows exceed the limits: whole chunks, and single rows of the last one.
    ///
    /// The newest row never counts. Only the sizes of the chunks are read, and the last chunk's keys.
    pub(crate) fn excess(&self, max_rows: usize, max_bytes: usize) -> usize {
        let (mut rows, mut bytes) = (self.len(), self.encoded_bytes());
        let mut chunks = self.chunks.iter().peekable();
        while let Some(chunk) = chunks.next() {
            let is_last = chunks.peek().is_none();
            if rows <= max_rows && bytes <= max_bytes {
                break;
            }
            if !is_last {
                rows -= chunk.len();
                bytes -= chunk.encoded_bytes();
                continue;
            }
            for key in chunk.keys() {
                if rows <= 1 || rows <= max_rows && bytes <= max_bytes {
                    break;
                }
                rows -= 1;
                bytes -= key.bytes;
            }
        }
        self.len() - rows
    }
}

fn sorted_unique(rows: impl IntoIterator<Item = IdRow>) -> Vec<Row> {
    let unique: BTreeMap<Arc<String>, Arc<TranscriptItem>> = rows.into_iter().collect();
    let mut rows: Vec<Row> = unique
        .into_iter()
        .map(|(id, item)| Row::new(id, item))
        .collect();
    rows.sort_unstable_by(|a, b| a.key.sort().cmp(&b.key.sort()));
    rows
}
