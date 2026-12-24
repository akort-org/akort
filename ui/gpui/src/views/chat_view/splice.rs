//! The list edits that turn one conversation into the next, without comparing messages both hold.

use std::ops::Range;
use std::sync::Arc;

use akort_client::{ThreadWindow, WindowDiff};

use super::rows::{ChatRows, Mark, RowMap};

/// Messages that both windows hold, by index in each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) old: usize,
    pub(super) new: usize,
    pub(super) len: usize,
}

/// Rows of the old list and the rows of the new one that take their place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hunk {
    pub(super) old: Range<usize>,
    pub(super) new: Range<usize>,
}

/// Which messages stay, and which of them have new content.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Alignment {
    pub(super) runs: Vec<Run>,
    /// Sorted, disjoint ranges of new indices.
    pub(super) changed: Vec<Range<usize>>,
    /// Messages read to find the runs.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) compared: usize,
}

impl Alignment {
    pub(super) fn of(old: &ThreadWindow, new: &ThreadWindow, diff: &WindowDiff) -> Self {
        match diff {
            WindowDiff::Reset => Self::around_a_reset(old, new),
            WindowDiff::Delta {
                trimmed_front,
                prepended,
                changed,
                ..
            } => Self {
                runs: vec![Run {
                    old: *trimmed_front,
                    new: *prepended,
                    len: old.len() - trimmed_front,
                }],
                changed: changed.clone(),
                #[cfg(any(test, feature = "test-support"))]
                compared: 0,
            },
        }
    }

    /// The longest common start and end, skipping chunks that both windows share.
    fn around_a_reset(old: &ThreadWindow, new: &ThreadWindow) -> Self {
        let shorter = old.len().min(new.len());
        let chunks = old.chunks().iter().zip(new.chunks());
        let shared: usize = chunks
            .take_while(|(a, b)| Arc::ptr_eq(a, b))
            .map(|(chunk, _)| chunk.len())
            .sum();
        let mut changed = Vec::new();
        #[cfg(any(test, feature = "test-support"))]
        let mut compared = 0;
        let mut is_same = |was: usize, is: usize| {
            #[cfg(any(test, feature = "test-support"))]
            {
                compared += 1;
            }
            if old.id(was) != new.id(is) {
                return false;
            }
            let rows = old.row(was).zip(new.row(is));
            if rows.is_some_and(|(was, is)| !Arc::ptr_eq(was, is)) {
                changed.push(is..is + 1);
            }
            true
        };
        let start = (shared..shorter).find(|ix| !is_same(*ix, *ix));
        let start = start.unwrap_or(shorter);
        let left = shorter - start;
        let end = (0..left).find(|back| !is_same(old.len() - 1 - back, new.len() - 1 - back));
        let end = end.unwrap_or(left);
        changed.sort_unstable_by_key(|range| range.start);
        Self {
            runs: vec![
                Run {
                    old: 0,
                    new: 0,
                    len: start,
                },
                Run {
                    old: old.len() - end,
                    new: new.len() - end,
                    len: end,
                },
            ],
            changed,
            #[cfg(any(test, feature = "test-support"))]
            compared,
        }
    }
}

/// The edits from `old` to `new`, first to last, when `runs` names the messages both hold.
pub(super) fn hunks(old: &ChatRows, new: &ChatRows, runs: &[Run]) -> Vec<Hunk> {
    let mut hunks = Hunks {
        old,
        new,
        found: Vec::new(),
    };
    let (mut was, mut is) = (0, 0);
    for run in runs {
        let starts = (old.map.cell_start(run.old), new.map.cell_start(run.new));
        hunks.push(was..starts.0, is..starts.1);
        hunks.push_changed_cells(*run);
        was = old.map.cell_start(run.old + run.len);
        is = new.map.cell_start(run.new + run.len);
    }
    hunks.push(was..old.len(), is..new.len());
    hunks.found
}

/// Where the row at `position` went when no hunk replaced it.
pub(super) fn shifted(position: usize, hunks: &[Hunk]) -> Option<usize> {
    let before = hunks.partition_point(|hunk| hunk.old.end <= position);
    if hunks
        .get(before)
        .is_some_and(|hunk| hunk.old.contains(&position))
    {
        return None;
    }
    let last = before.checked_sub(1).map(|ix| &hunks[ix]);
    Some(last.map_or(position, |hunk| hunk.new.end + (position - hunk.old.end)))
}

struct Hunks<'a> {
    old: &'a ChatRows,
    new: &'a ChatRows,
    found: Vec<Hunk>,
}

impl Hunks<'_> {
    /// Adds a replaced range without the rows it starts or ends with on both sides.
    fn push(&mut self, mut old: Range<usize>, mut new: Range<usize>) {
        let id = |rows: &ChatRows, position| rows.row(position).map(|row| row.id);
        let is_same = |was, is| id(self.old, was) == id(self.new, is);
        while !old.is_empty() && !new.is_empty() && is_same(old.start, new.start) {
            (old.start, new.start) = (old.start + 1, new.start + 1);
        }
        while !old.is_empty() && !new.is_empty() && is_same(old.end - 1, new.end - 1) {
            (old.end, new.end) = (old.end - 1, new.end - 1);
        }
        if !(old.is_empty() && new.is_empty()) {
            self.found.push(Hunk { old, new });
        }
    }

    /// Compares the marks of messages that both sides hold; unmarked ones are one equal row each.
    fn push_changed_cells(&mut self, run: Run) {
        let (old, new) = (&self.old.map, &self.new.map);
        if Arc::ptr_eq(old.sparse(), new.sparse()) {
            return;
        }
        let was = old.marks_in(run.old..run.old + run.len);
        let is = new.marks_in(run.new..run.new + run.len);
        let mut was = was.map(|(ix, mark)| (ix - run.old, mark)).peekable();
        let mut is = is.map(|(ix, mark)| (ix - run.new, mark)).peekable();
        let mut cells: Vec<usize> = Vec::new();
        while let Some(at) = [was.peek(), is.peek()]
            .into_iter()
            .flatten()
            .map(|(at, _)| *at)
            .min()
        {
            let marks = [
                was.next_if(|(ix, _)| *ix == at).map(|(_, mark)| mark),
                is.next_if(|(ix, _)| *ix == at).map(|(_, mark)| mark),
            ];
            if !has_same_rows(marks) {
                cells.push(at);
            }
        }
        let cell = |map: &RowMap, ix| map.cell_start(ix)..map.cell_start(ix + 1);
        for at in cells {
            self.push(cell(old, run.old + at), cell(new, run.new + at));
        }
    }
}

/// False also when only one side has a mark, whose cell is then compared row by row.
fn has_same_rows(marks: [Option<&Mark>; 2]) -> bool {
    let [Some(was), Some(is)] = marks else {
        return false;
    };
    let ids = was.before.iter().zip(&is.before);
    was.item == is.item
        && was.before.len() == is.before.len()
        && ids.into_iter().all(|(was, is)| was.id == is.id)
}
