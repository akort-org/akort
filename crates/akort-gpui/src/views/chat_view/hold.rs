//! Keeps the first message on screen at its height while rows above it come and go.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{AnyElement, Bounds, ListOffset, ListState, Pixels, Size, canvas, div, point, px};

use super::rows::{ChatRows, RowId};
use super::splice::{Hunk, shifted};

/// A row that the next layout puts `y` below the top of the list, whatever height the rows above it get.
#[derive(Clone, Debug)]
struct Hold {
    row: RowId,
    y: Pixels,
    /// The scroll position the hold was made with; any other means the reader scrolled since.
    top: ListOffset,
}

/// The hold of one list, for a single layout.
#[derive(Clone, Default)]
pub(super) struct HoldSlot(Rc<RefCell<Option<Hold>>>);

/// Where a kept row stood, and where it stands now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Kept {
    /// `None` when another row stands in for one that is gone.
    pub(super) old: Option<usize>,
    pub(super) new: usize,
    /// Its top from the top of the list; negative when it is partly scrolled out.
    pub(super) y: Pixels,
}

impl HoldSlot {
    /// Drops a hold that a scroll since `keep` overrules.
    pub(super) fn settle(&self, list: &ListState) {
        let top = list.logical_scroll_top();
        self.0.borrow_mut().take_if(|hold| hold.top != top);
    }

    pub(super) fn clear(&self) {
        self.0.borrow_mut().take();
    }

    /// The first message on screen that stays, unless the list keeps its place by itself.
    pub(super) fn first_kept(
        &self,
        list: &ListState,
        old: &ChatRows,
        new: &ChatRows,
        hunks: &[Hunk],
        replacement: impl Fn(&RowId) -> Option<RowId>,
    ) -> Option<Kept> {
        let place = |position: usize, id: &RowId| {
            shifted(position, hunks)
                .or_else(|| new.position_of(id))
                .or_else(|| new.position_of(&replacement(id)?))
        };
        self.settle(list);
        if let Some(hold) = &*self.0.borrow()
            && let Some(old) = old.position_of(&hold.row)
            && let Some(new) = place(old, &hold.row)
        {
            return Some(Kept {
                old: Some(old),
                new,
                y: hold.y,
            });
        }
        let top = list.logical_scroll_top();
        (top.item_ix..old.len()).find_map(|position| {
            let id = old.row(position)?.id;
            // Rows inserted under the control would push the messages below it down.
            if id == RowId::Older {
                return None;
            }
            Some(Kept {
                old: Some(position),
                new: place(position, &id)?,
                y: y_of(list, position),
            })
        })
    }

    /// `first_kept` between a full conversation and its errors, by message index instead of row by row.
    pub(super) fn first_listed(
        &self,
        list: &ListState,
        old: &ChatRows,
        new: &ChatRows,
    ) -> Option<Kept> {
        self.clear();
        let mut rows = list.logical_scroll_top().item_ix..old.len();
        let (position, index) = rows.find_map(|at| Some((at, old.row(at)?.item?)))?;
        if let Some(same) = new.map.position_of_message(index) {
            return Some(Kept {
                old: Some(position),
                new: same,
                y: y_of(list, position),
            });
        }
        Some(Kept {
            old: None,
            new: new.map.cell_start(index).min(new.len().checked_sub(1)?),
            y: px(0.0),
        })
    }

    /// Whether `ListState` leaves the row where it is, because nothing changes between it and the top.
    pub(super) fn is_kept_by_list(&self, list: &ListState, kept: Kept, hunks: &[Hunk]) -> bool {
        let top = list.logical_scroll_top().item_ix;
        let Some(old) = kept.old.filter(|_| self.0.borrow().is_none()) else {
            return false;
        };
        shifted(old, hunks) == Some(kept.new)
            && shifted(top, hunks).is_some_and(|new| new + (old - top) == kept.new)
    }

    /// Puts the row at `position` at `y`, now when rows above it do not matter, else in the next layout.
    pub(super) fn keep(
        &self,
        list: &ListState,
        position: usize,
        row: RowId,
        y: Pixels,
        padding_top: Pixels,
    ) {
        self.clear();
        let is_exact = y <= px(0.0) || position == 0;
        list.scroll_to(ListOffset {
            item_ix: position,
            // The list honours a request only for a place above its top edge.
            offset_in_item: if is_exact {
                (-y).max(px(0.0))
            } else {
                padding_top + px(1.0)
            },
        });
        if !is_exact {
            let top = list.logical_scroll_top();
            *self.0.borrow_mut() = Some(Hold { row, y, top });
        }
    }

    /// Wraps the held row so that this layout runs once more, with the row at its place.
    pub(super) fn wrap(&self, row: &RowId, element: AnyElement, viewport: Pixels) -> AnyElement {
        if !self
            .0
            .borrow()
            .as_ref()
            .is_some_and(|hold| hold.row == *row)
        {
            return element;
        }
        let slot = self.clone();
        let request =
            move |bounds: Bounds<Pixels>, window: &mut gpui::Window, _: &mut gpui::App| {
                if let Some(hold) = slot.0.borrow_mut().take() {
                    let origin = point(bounds.left(), bounds.top() - hold.y);
                    window.request_autoscroll(Bounds::new(origin, Size::default()));
                }
            };
        // The height keeps the list from filling the viewport from above before it sees the request.
        div()
            .relative()
            .w_full()
            .pb(viewport)
            .child(element)
            .child(
                canvas(request, |_, (), _, _| {})
                    .absolute()
                    .top_0()
                    .size_0(),
            )
            .into_any_element()
    }
}

/// A row that no layout measured counts as the first one, so the list starts with it.
fn y_of(list: &ListState, position: usize) -> Pixels {
    let top = list.logical_scroll_top();
    if position == top.item_ix {
        return -top.offset_in_item;
    }
    let Some(bounds) = list.bounds_for_item(position) else {
        tracing::debug!(
            position,
            "the kept row was not on screen; the list starts with it"
        );
        return px(0.0);
    };
    bounds.top() - list.viewport_bounds().top()
}
