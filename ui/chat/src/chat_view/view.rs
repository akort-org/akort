//! The state of one conversation, and the only place that edits its list.

use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;

use akort_client::{ThreadWindow, WindowDiff};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, FollowMode, List, ListAlignment, ListOffset, ListState, ScrollHandle,
    SharedString, Window, div, list, px,
};

use super::groups::Groups;
use super::hold::HoldSlot;
use super::late::LateRows;
use super::model::{ChatModel, ChatStyle};
use super::older::TopWatch;
use super::older_search::Search;
use super::registry::Surface;
use super::rows::{ChatRows, Row, RowId, RowMap};
use super::splice::{Alignment, hunks};
use super::state::{CodeBlock, ReaderState};
use crate::agent_chat::selectable_text::ActiveAssistantSelection;
use crate::coordinator::JumpFilter;

/// Rows this far outside the viewport are measured ahead of scrolling.
pub(super) const OVERDRAW: f32 = 400.0;
/// Distance from the end that still counts as the end.
const TAIL_TOLERANCE: f32 = 1.0;

/// Space above the row at a position, which may depend on the row before it.
pub(crate) type RowGap = fn(&ChatRows, usize, ChatStyle) -> f32;

/// What a row renderer gets.
pub(crate) struct RowScope {
    pub(crate) rows: ChatRows,
    pub(crate) row: Row,
}

/// Where the reader is after a sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tail {
    pub(crate) is_at_end: bool,
    /// Messages that came since the reader was last at the end.
    pub(crate) unread: usize,
}

#[doc(hidden)]
pub struct ChatView {
    surface: Surface,
    gap: RowGap,
    pub(super) list: ListState,
    pub(super) model: ChatModel,
    pub(super) rows: ChatRows,
    groups: Option<Groups>,
    hold: HoldSlot,
    late: LateRows,
    /// The newest message when the reader was last at the end.
    last_seen: Option<String>,
    reader: ReaderState,
    pub(super) top: TopWatch,
    pub(super) search: Option<Search>,
}

impl ChatView {
    pub(crate) fn new(surface: Surface, gap: RowGap) -> Self {
        let list = ListState::new(0, ListAlignment::Top, px(OVERDRAW));
        list.set_follow_mode(FollowMode::Tail);
        Self {
            surface,
            gap,
            top: TopWatch::of(&list),
            search: None,
            list,
            model: ChatModel::default(),
            rows: ChatRows::default(),
            groups: None,
            hold: HoldSlot::default(),
            late: LateRows::default(),
            last_seen: None,
            reader: ReaderState::default(),
        }
    }

    /// Brings the list up to date. Call it in the frame that draws the rows, before `render_rows`.
    ///
    /// Without errors to list it keeps the rows of the filter before, so that the reader keeps the place in them.
    pub(crate) fn sync(&mut self, model: &ChatModel) -> Tail {
        let held = self.filter();
        if model.filter() == JumpFilter::Errors && held != JumpFilter::Errors {
            let tail = self.sync_rows(&model.filtered(held));
            if !self.groups.as_ref().is_some_and(Groups::has_errors) {
                return tail;
            }
        }
        self.sync_rows(model)
    }

    /// Which rows the list holds.
    pub(crate) fn filter(&self) -> JumpFilter {
        self.model.filter()
    }

    fn sync_rows(&mut self, model: &ChatModel) -> Tail {
        let is_new = |id: &SharedString| !self.model.outgoing.contains(id);
        let is_sent_now = model.shows_tail() && model.outgoing.iter().any(is_new);
        let is_at_end = is_sent_now || self.is_at_end();
        if !self.model.has_same_rows(model) {
            self.apply(model, is_at_end);
        }
        // A sent message or a card changes height without a change of rows.
        let tail = self.rows.map.tail_start()..self.rows.len();
        if !tail.is_empty() {
            self.list.remeasure_items(tail);
        }
        if self.model.style != model.style {
            self.list.remeasure();
        }
        self.model = model.clone();
        if is_at_end {
            if self.list.is_following_tail() {
                self.hold.clear();
            } else {
                self.scroll_to_end();
            }
            let newest = model.window.len().checked_sub(1);
            self.last_seen = newest.and_then(|index| model.window.id(index).cloned());
        }
        Tail {
            is_at_end,
            unread: self.unread(),
        }
    }

    /// The rows near the viewport, each from `render_row`, which must not sync or scroll this view.
    pub(crate) fn render_rows(
        &self,
        render_row: impl Fn(RowScope, &mut Window, &mut App) -> Option<AnyElement> + 'static,
    ) -> List {
        self.hold.settle(&self.list);
        let (rows, hold, late) = (self.rows.clone(), self.hold.clone(), self.late.clone());
        let (gap, style) = (self.gap, self.model.style);
        let surface = self.surface;
        list(self.list.clone(), move |position, window, cx| {
            let Some(row) = rows.row(position) else {
                tracing::error!(
                    ?surface,
                    position,
                    rows = rows.len(),
                    "the list has a row the view lacks"
                );
                return div().into_any_element();
            };
            #[cfg(any(test, feature = "test-support"))]
            akort_ui_kit::scale_counters::built(counted_as(surface));
            let id = row.id.clone();
            let scope = RowScope {
                rows: rows.clone(),
                row,
            };
            let element = late.build(&id, cx, |cx| render_row(scope, window, cx));
            let element = match element {
                Some(element) => div()
                    .id(id.element_id())
                    .w_full()
                    .min_w_0()
                    .pt(px(gap(&rows, position, style)))
                    .child(element)
                    .into_any_element(),
                None => div().into_any_element(),
            };
            hold.wrap(&id, element, window.viewport_size().height)
        })
        .size_full()
        .pt(style.padding.top)
        .pr(style.padding.right)
        .pb(style.padding.bottom)
        .pl(style.padding.left)
    }

    #[doc(hidden)]
    pub fn rows(&self) -> &ChatRows {
        &self.rows
    }

    /// Where a row was in the last layout: above the viewport, on screen, or below it or not measured yet.
    pub(crate) fn side_of_row(&self, id: &RowId) -> Option<Ordering> {
        let position = self.rows.position_of(id)?;
        let top = self.list.logical_scroll_top().item_ix;
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.0) {
            return Some(Ordering::Greater);
        }
        if position < top {
            // A list told to go to its end has its top there until the next layout.
            let is_end = top == self.rows.len() && position + 1 == top;
            return Some(if is_end {
                Ordering::Equal
            } else {
                Ordering::Less
            });
        }
        let bounds = |position| self.list.bounds_for_item(position);
        // A row due to be measured again still starts where the one before it ends.
        let start = bounds(position).map(|row| row.top()).or_else(|| {
            let before = position.checked_sub(1).filter(|before| *before >= top)?;
            Some(bounds(before)?.bottom())
        });
        let is_below = match start {
            Some(start) => start + self.model.style.padding.top >= viewport.bottom(),
            None => position != top,
        };
        Some(if is_below {
            Ordering::Greater
        } else {
            Ordering::Equal
        })
    }

    /// Follows new messages again.
    pub(crate) fn scroll_to_end(&self) {
        self.hold.clear();
        self.list.set_follow_mode(FollowMode::Tail);
    }

    /// Puts a row at the top; false when the conversation has no such row.
    #[doc(hidden)]
    pub fn scroll_to_row(&self, id: &RowId) -> bool {
        let Some(item_ix) = self.rows.position_of(id) else {
            return false;
        };
        self.hold.clear();
        self.list.scroll_to(ListOffset {
            item_ix,
            offset_in_item: px(0.0),
        });
        true
    }

    /// Measures the rows that waited for this load again.
    pub(super) fn load_ended(&self, key: &str) {
        for row in self.late.take(key) {
            self.remeasure_row(&row);
        }
    }

    /// The row's height changed for a reason that neither the model nor `late` shows.
    pub(crate) fn remeasure_row(&self, id: &RowId) {
        if let Some(position) = self.rows.position_of(id) {
            self.list.remeasure_items(position..position + 1);
        }
    }

    #[doc(hidden)]
    pub fn selection(&self) -> Option<&ActiveAssistantSelection> {
        self.reader.selection.as_ref()
    }

    /// Use `registry::select` for a new selection, so that no other conversation keeps one.
    pub(crate) fn set_selection(
        &mut self,
        selection: Option<ActiveAssistantSelection>,
        cx: &mut Context<Self>,
    ) {
        if self.reader.selection != selection {
            self.reader.selection = selection;
            cx.notify();
        }
    }

    /// The sideways scroll of a code block, for `track_scroll`; it outlives the row's element.
    #[doc(hidden)]
    pub fn code_scroll(&mut self, block: CodeBlock) -> ScrollHandle {
        self.reader.code_scroll(block)
    }

    #[cfg(test)]
    pub(super) fn waiting_rows(&self) -> usize {
        self.late.len()
    }

    #[cfg(test)]
    pub(super) fn list(&self) -> &ListState {
        &self.list
    }

    /// Whether the last layout, moved by any scroll since, ends at the last row.
    fn is_at_end(&self) -> bool {
        if self.list.is_following_tail() {
            return true;
        }
        let Some(last) = self.list.item_count().checked_sub(1) else {
            return true;
        };
        // `bounds_for_item` leaves the list's padding out.
        let padding = self.model.style.padding;
        self.list.bounds_for_item(last).is_some_and(|last| {
            last.bottom() + padding.top + padding.bottom
                <= self.list.viewport_bounds().bottom() + px(TAIL_TOLERANCE)
        })
    }

    fn unread(&self) -> usize {
        let seen = self.last_seen.as_ref();
        let first = seen.and_then(|id| self.model.window.index_of(id));
        self.rows.map.shown_from(first.map_or(0, |index| index + 1))
    }

    fn apply(&mut self, model: &ChatModel, is_at_end: bool) {
        let old = self.rows.clone();
        let diff = model.window.diff(&old.window);
        let rows = ChatRows {
            window: Arc::clone(&model.window),
            map: self.next_map(model, &diff),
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

    fn next_map(&mut self, model: &ChatModel, diff: &WindowDiff) -> RowMap {
        let old = &self.rows;
        let signed =
            |rows: usize| i64::try_from(rows).expect("a window has fewer rows than i64 counts");
        let origin = match diff {
            WindowDiff::Reset => 0,
            WindowDiff::Delta {
                trimmed_front,
                prepended,
                ..
            } => old.map.origin() + signed(*trimmed_front) - signed(*prepended),
        };
        let sparse = match &model.coordinator {
            None => {
                self.groups = None;
                Arc::default()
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
                if is_moved || !is_same || is_reset(diff) {
                    Arc::new(groups.rows(&model.window, coordinator, origin))
                } else {
                    Arc::clone(old.map.sparse())
                }
            }
        };
        let mut tail: Vec<RowId> = Vec::new();
        if model.shows_tail() {
            tail.extend(model.outgoing.iter().cloned().map(RowId::Outgoing));
            tail.extend(model.verification.clone().map(RowId::Verification));
        }
        RowMap::new(
            model.window.len(),
            origin,
            model.shows_older(),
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

#[cfg(any(test, feature = "test-support"))]
fn counted_as(surface: Surface) -> akort_ui_kit::scale_counters::Surface {
    match surface {
        Surface::Coordinator => akort_ui_kit::scale_counters::Surface::Coordinator,
        Surface::InlineAgent | Surface::Popout => akort_ui_kit::scale_counters::Surface::AgentChat,
    }
}

fn is_reset(diff: &WindowDiff) -> bool {
    matches!(diff, WindowDiff::Reset)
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

#[cfg(test)]
#[path = "scroll_tests.rs"]
mod tests;
