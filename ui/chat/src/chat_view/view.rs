//! The state of one conversation, and the only place that edits its list.

mod apply;

use std::cmp::Ordering;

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
use super::reply_start::StartLoad;
use super::rows::{ChatRows, Row, RowId};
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
    /// It shows more of the text right above it.
    pub(crate) goes_on: bool,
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
    pub(super) reader: ReaderState,
    pub(super) top: TopWatch,
    pub(super) start: StartLoad,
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
            start: StartLoad::default(),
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
        if self.start.is_given_up || !self.model.has_same_rows(model) {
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
                goes_on: rows.goes_on_from_above(position),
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
}

#[cfg(any(test, feature = "test-support"))]
fn counted_as(surface: Surface) -> akort_ui_kit::scale_counters::Surface {
    match surface {
        Surface::Coordinator => akort_ui_kit::scale_counters::Surface::Coordinator,
        Surface::InlineAgent | Surface::Popout => akort_ui_kit::scale_counters::Surface::AgentChat,
    }
}

#[cfg(test)]
#[path = "scroll_tests.rs"]
mod tests;
