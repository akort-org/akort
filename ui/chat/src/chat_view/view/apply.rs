//! Turns the list of one conversation into the next, and measures the rows that look different.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use akort_client::{ThreadWindow, WindowDiff};
use gpui::{SharedString, px};

use super::ChatView;
#[cfg(any(test, feature = "test-support"))]
use super::counted_as;
use crate::chat_view::model::ChatModel;
use crate::chat_view::replies::Layout;
use crate::chat_view::reply_rows::ReplyStart;
use crate::chat_view::rows::{ChatRows, ItemRow, Mark, RowId, RowMap, Sparse};
use crate::chat_view::splice::{Alignment, Hunk, hunks};

fn as_key(rows: usize) -> i64 {
    i64::try_from(rows).expect("a window has fewer rows than i64 counts")
}

impl ChatView {
    pub(super) fn apply(&mut self, model: &ChatModel, is_at_end: bool) {
        let old = self.rows.clone();
        let diff = model.window.diff(&old.window);
        let selected = self.selected_layout();
        let waited = old.replies().waiting();
        let measured = self.follow_replies(model, &diff);
        let has_same_waiting = match (waited, old.replies().waiting()) {
            (0, 0) => true,
            (was, is) => was == is && !moves_front(&diff),
        };
        let rows = ChatRows {
            window: Arc::clone(&model.window),
            map: self.next_map(model, &diff, has_same_waiting),
            replies: Rc::clone(&old.replies),
        };
        let alignment = Alignment::of(&old.window, &rows.window, &diff);
        #[cfg(any(test, feature = "test-support"))]
        akort_ui_kit::scale_counters::visited(counted_as(self.surface), alignment.compared);
        // A list of errors shares no run of rows with the full conversation.
        let has_runs = self.model.shows_tail() == model.shows_tail();
        let runs = if has_runs { &*alignment.runs } else { &[] };
        let hunks = hunks(&old, &rows, runs);
        let host_row = |id: &RowId| match id {
            RowId::Outgoing(request) => {
                let host = model.request_rows.get(request)?;
                Some(RowId::Item(SharedString::from(host.to_owned())))
            }
            _ => None,
        };
        let kept = match (is_at_end, has_runs) {
            (true, _) => None,
            (false, true) => self
                .hold
                .first_kept(&self.list, &old, &rows, &hunks, host_row),
            (false, false) => self.hold.first_listed(&self.list, &old, &rows),
        };
        let kept = kept.map(|kept| {
            let before = kept
                .old
                .map(|position| (self.gap)(&old, position, self.model.style));
            let after = (self.gap)(&rows, kept.new, model.style);
            (kept, kept.y + px(before.unwrap_or(after) - after))
        });
        let kept = kept.filter(|(kept, y)| {
            *y != kept.y || !self.hold.is_kept_by_list(&self.list, *kept, &hunks)
        });
        for hunk in hunks.iter().rev() {
            self.list.splice(hunk.old.clone(), hunk.new.len());
        }
        debug_assert_eq!(self.list.item_count(), rows.len());
        for range in &alignment.changed {
            self.remeasure(rows.map.cell_start(range.start)..rows.map.cell_start(range.end));
        }
        self.remeasure_changed_groups(model, &rows);
        self.remeasure_replies(&old, &rows, measured, &hunks);
        self.drop_moved_selection(selected, &rows);
        if let Some((kept, y)) = kept
            && let Some(row) = rows.row(kept.new)
        {
            let padding_top = model.style.padding.top;
            self.hold.keep(&self.list, kept.new, row.id, y, padding_top);
        }
        if is_reset(&diff) {
            self.last_seen = self
                .last_seen
                .take()
                .and_then(|id| last_common(&id, &old.window, &rows.window));
        }
        if loses_rows(&diff) {
            self.reader.retain_loaded(&rows.window);
        }
        self.late.retain(|row| rows.position_of(row).is_some());
        self.rows = rows;
    }

    /// Follows the replies and gives up on a start that cannot be loaded. Returns the messages to measure.
    fn follow_replies(&mut self, model: &ChatModel, diff: &WindowDiff) -> Vec<String> {
        let mut replies = self.rows.replies.borrow_mut();
        let mut measured = replies.update(&self.rows.window, &model.window, diff);
        if std::mem::take(&mut self.start.is_given_up) {
            measured.extend(replies.show_source());
        }
        #[cfg(any(test, feature = "test-support"))]
        akort_ui_kit::scale_counters::visited(counted_as(self.surface), replies.take_read());
        measured
    }

    /// Measures replies that look different, and rows that got or lost a header with their neighbour.
    fn remeasure_replies(
        &self,
        old: &ChatRows,
        rows: &ChatRows,
        changed: Vec<String>,
        hunks: &[Hunk],
    ) {
        let changed = changed.iter().filter_map(|id| rows.window.index_of(id));
        let changed = changed.filter_map(|index| rows.map.position_of_message(index));
        let below = hunks.iter().filter(|hunk| {
            hunk.new.end < rows.len()
                && old.goes_on_from_above(hunk.old.end) != rows.goes_on_from_above(hunk.new.end)
        });
        let mut positions: Vec<usize> = changed.chain(below.map(|hunk| hunk.new.end)).collect();
        positions.sort_unstable();
        positions.dedup();
        for run in positions.chunk_by(|a, b| a + 1 == *b) {
            self.remeasure(run[0]..run[0] + run.len());
        }
    }

    fn selected_layout(&self) -> Option<Layout> {
        let selection = self.reader.selection.as_ref()?;
        Some(self.rows.replies().layout_of(&selection.source_item_id))
    }

    /// Clears a selection whose text now stands elsewhere, given the `layout` of its row before.
    fn drop_moved_selection(&mut self, layout: Option<Layout>, rows: &ChatRows) {
        let Some((layout, selection)) = layout.zip(self.reader.selection.as_ref()) else {
            return;
        };
        let item = &selection.source_item_id;
        let end = selection.selected_source().map_or(0, |source| source.end);
        let replies = rows.replies();
        if replies.layout_of(item) != layout || !replies.shows_up_to(item, end) {
            tracing::debug!(%item, "selection cleared; its text moved");
            self.reader.selection = None;
        }
    }

    fn next_map(&mut self, model: &ChatModel, diff: &WindowDiff, has_same_waiting: bool) -> RowMap {
        let old = &self.rows;
        let origin = match diff {
            WindowDiff::Reset => 0,
            WindowDiff::Delta {
                trimmed_front,
                prepended,
                ..
            } => old.map.origin() + as_key(*trimmed_front) - as_key(*prepended),
        };
        let sparse = match &model.coordinator {
            None => {
                let had_groups = self.groups.take().is_some();
                if has_same_waiting && !had_groups {
                    Arc::clone(old.map.sparse())
                } else {
                    let hidden = Mark {
                        item: ItemRow::Hidden,
                        ..Mark::default()
                    };
                    let waiting = old.waiting_in(&model.window);
                    let marks = waiting.iter().map(|index| origin + as_key(*index));
                    let marks = marks.map(|key| (key, hidden.clone()));
                    Arc::new(Sparse::new(true, marks, Vec::new()))
                }
            }
            Some(coordinator) => {
                let held = self.model.coordinator.as_ref();
                let is_same = held.is_some_and(|held| held.has_same_rows(coordinator));
                // New groups have to read every message once.
                let is_new = self.groups.is_none();
                let seen = if is_new { &WindowDiff::Reset } else { diff };
                let groups = self.groups.get_or_insert_default();
                let switch = coordinator.route_switch.as_ref();
                let is_moved = groups.update(&old.window, model, switch, seen);
                if is_moved || !is_same || !has_same_waiting || is_reset(diff) {
                    let waiting = old.waiting_in(&model.window);
                    Arc::new(groups.rows(&model.window, coordinator, origin, &waiting))
                } else {
                    Arc::clone(old.map.sparse())
                }
            }
        };
        // It also says why a reply without its start looks as it does.
        let lacks_start = model.shows_tail() && old.reply_start() != ReplyStart::Loaded;
        let mut tail: Vec<RowId> = Vec::new();
        if model.shows_tail() {
            tail.extend(model.outgoing.iter().cloned().map(RowId::Outgoing));
            tail.extend(model.verification.clone().map(RowId::Verification));
        }
        RowMap::new(
            model.window.len(),
            origin,
            model.shows_older() || lacks_start,
            sparse,
            tail.into(),
        )
    }

    fn remeasure(&self, range: Range<usize>) {
        if !range.is_empty() {
            self.list.remeasure_items(range);
        }
    }

    /// Cards and dividers show agents and batches, which change without any message.
    fn remeasure_changed_groups(&self, model: &ChatModel, rows: &ChatRows) {
        let (Some(old), Some(new)) = (&self.model.coordinator, &model.coordinator) else {
            return;
        };
        let has_same_agents = Arc::ptr_eq(&old.agents, &new.agents);
        let has_same_waves = Arc::ptr_eq(&old.waves, &new.waves);
        if has_same_agents && has_same_waves {
            return;
        }
        for id in rows.map.sparse().extra_ids() {
            let is_same = match id {
                RowId::Worker(id) => {
                    has_same_agents || old.agents.get(&**id) == new.agents.get(&**id)
                }
                RowId::Batch(id) => has_same_waves || old.waves.get(&**id) == new.waves.get(&**id),
                _ => true,
            };
            if !is_same && let Some(position) = rows.position_of(id) {
                self.remeasure(position..position + 1);
            }
        }
    }
}

fn is_reset(diff: &WindowDiff) -> bool {
    matches!(diff, WindowDiff::Reset)
}

/// Whether messages came or left before the ones that stay.
fn moves_front(diff: &WindowDiff) -> bool {
    !matches!(
        diff,
        WindowDiff::Delta {
            trimmed_front: 0,
            prepended: 0,
            ..
        }
    )
}

fn loses_rows(diff: &WindowDiff) -> bool {
    !matches!(
        diff,
        WindowDiff::Delta {
            trimmed_front: 0,
            ..
        }
    )
}

/// The last message at `id` or before it that both windows hold.
fn last_common(id: &str, old: &ThreadWindow, new: &ThreadWindow) -> Option<String> {
    let index = old.index_of(id)?;
    let mut ids = (0..=index).rev().filter_map(|index| old.id(index));
    ids.find(|id| new.index_of(id).is_some()).cloned()
}
