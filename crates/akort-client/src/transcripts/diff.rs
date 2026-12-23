//! What changed between two windows of one thread, found by comparing pointers.

use std::ops::Range;
use std::sync::Arc;

use super::chunk::TranscriptChunk;
use super::counters;
use super::window::ThreadWindow;

/// How to turn a list of the previous window's rows into the new window's rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowDiff {
    /// Rows were removed, inserted or reordered inside the window, or none is left: rebuild the list.
    Reset,
    /// Apply in field order:
    /// 1. remove `trimmed_front` rows from the front;
    /// 2. insert the new window's first `prepended` rows at the front;
    /// 3. add the new window's last `appended` rows at the end;
    /// 4. replace the rows in `changed`, which are sorted, disjoint ranges of new indices.
    Delta {
        trimmed_front: usize,
        prepended: usize,
        appended: usize,
        changed: Vec<Range<usize>>,
    },
}

impl WindowDiff {
    /// No row differs; `older` and staleness are not part of a diff.
    pub fn is_unchanged(&self) -> bool {
        matches!(self, Self::Delta { trimmed_front: 0, prepended: 0, appended: 0, changed } if changed.is_empty())
    }
}

/// A place in a window that moves forward over chunks.
struct Cursor<'a> {
    chunks: &'a [Arc<TranscriptChunk>],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(window: &'a ThreadWindow, index: usize) -> Self {
        let (chunk, at) = window.place(index).unwrap_or_default();
        Self {
            chunks: &window.chunks()[chunk..],
            at,
        }
    }

    fn advance(&mut self, rows: usize) {
        self.at += rows;
        if self.at == self.chunks[0].len() {
            (self.chunks, self.at) = (&self.chunks[1..], 0);
        }
    }
}

impl ThreadWindow {
    /// Compares with an earlier window of the same thread; a chunk both windows share is skipped unread.
    pub fn diff(&self, previous: &Self) -> WindowDiff {
        self.delta(previous).unwrap_or(WindowDiff::Reset)
    }

    fn delta(&self, previous: &Self) -> Option<WindowDiff> {
        let (trimmed_front, prepended) = self.alignment(previous)?;
        let kept = previous.len() - trimmed_front;
        let appended = self.len().checked_sub(prepended + kept)?;
        let mut changed: Vec<Range<usize>> = Vec::new();
        let mut index = prepended;
        let end = prepended + kept;
        let (mut old, mut new) = (
            Cursor::new(previous, trimmed_front),
            Cursor::new(self, prepended),
        );
        while index < end {
            let (old_chunk, new_chunk) = (&old.chunks[0], &new.chunks[0]);
            let mut step = 1;
            if old.at == new.at && Arc::ptr_eq(old_chunk, new_chunk) {
                step = new_chunk.len() - new.at;
            } else {
                counters::rows_visited(1);
                let (old_id, new_id) = (&old_chunk.keys()[old.at].id, &new_chunk.keys()[new.at].id);
                if old_id != new_id {
                    return None;
                }
                if !Arc::ptr_eq(&old_chunk.rows()[old.at], &new_chunk.rows()[new.at]) {
                    match changed.last_mut() {
                        Some(range) if range.end == index => range.end += 1,
                        _ => changed.push(index..index + 1),
                    }
                }
            }
            old.advance(step);
            new.advance(step);
            index += step;
        }
        Some(WindowDiff::Delta {
            trimmed_front,
            prepended,
            appended,
            changed,
        })
    }

    /// The first row both windows hold, as rows before it in the previous and in this window.
    fn alignment(&self, previous: &Self) -> Option<(usize, usize)> {
        let Some(first) = self.id(0) else {
            return Some((previous.len(), 0));
        };
        if previous.is_empty() {
            return Some((0, 0));
        }
        if let Some(trimmed) = previous.index_of(first) {
            return Some((trimmed, 0));
        }
        previous
            .ids()
            .inspect(|_| counters::rows_visited(1))
            .enumerate()
            .find_map(|(trimmed, id)| Some((trimmed, self.index_of(id)?)))
    }
}
