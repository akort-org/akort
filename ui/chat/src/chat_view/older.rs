//! When a conversation asks for older messages by itself: the reader nears its top, or it leaves the viewport empty.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{Context, Entity, ListState, Pixels, SharedString, canvas, px};

use super::reply_start::StartStep;
use super::rows::RowId;
use super::view::{ChatView, OVERDRAW};
use akort_ui_session::session::DesktopSession;
use akort_ui_session::session::older_pages::{OlderStatus, OlderTrigger};

/// The reader is near the top when fewer viewports than this are above.
const VIEWPORTS_AHEAD: f32 = 2.0;
/// Pages in a row that may leave the viewport unfilled, such as those of messages that draw nothing.
pub(super) const PAGES_BY_ITSELF: usize = 5;

/// Remembers what was asked for, so that one arrival at the top is one request.
#[derive(Default)]
pub(super) struct TopWatch {
    /// The reader scrolled since the last layout.
    is_scrolled: Rc<Cell<bool>>,
    /// The oldest message at the last request, until the reader leaves the top.
    asked_at: Option<Option<String>>,
    fills: usize,
}

/// The top of a conversation in the last layout.
struct Top {
    oldest: Option<String>,
    is_near: bool,
    is_filled: bool,
}

impl TopWatch {
    pub(super) fn of(list: &ListState) -> Self {
        let watch = Self::default();
        let is_scrolled = Rc::clone(&watch.is_scrolled);
        // The list is borrowed while this runs.
        list.set_scroll_handler(move |event, _, _| is_scrolled.set(!event.is_following_tail));
        watch
    }

    fn next(&mut self, top: Top, is_scrolled: bool) -> Option<OlderTrigger> {
        if !top.is_near {
            self.asked_at = None;
        }
        if top.is_filled {
            self.fills = 0;
        }
        if self.asked_at.as_ref() == Some(&top.oldest) {
            return None;
        }
        let trigger = if !top.is_filled {
            if self.fills == PAGES_BY_ITSELF {
                return None;
            }
            self.fills += 1;
            if self.fills == PAGES_BY_ITSELF {
                tracing::info!(
                    pages = PAGES_BY_ITSELF,
                    "older messages do not fill the conversation; the rest is left to the button"
                );
            }
            OlderTrigger::Fill
        } else if top.is_near && is_scrolled {
            OlderTrigger::Scroll
        } else {
            return None;
        };
        self.asked_at = Some(top.oldest);
        Some(trigger)
    }
}

impl ChatView {
    /// What the layout that just ended asks for; `can_load` when a page is neither on its way nor refused.
    pub(super) fn older_trigger(&mut self, can_load: bool) -> Option<OlderTrigger> {
        let is_scrolled = self.top.is_scrolled.take();
        if !can_load || self.rows.position_of(&RowId::Older).is_none() {
            return None;
        }
        let top = self.measured_top()?;
        self.top.next(top, is_scrolled)
    }

    fn measured_top(&self) -> Option<Top> {
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.0) {
            return None;
        }
        let first = self.list.logical_scroll_top();
        let padding = self.model.style.padding;
        let ends = first.item_ix == 0 && first.offset_in_item <= px(0.0);
        let last = self.rows.len().checked_sub(1);
        let last = last.and_then(|last| self.list.bounds_for_item(last));
        let is_filled = !ends
            || last.is_none_or(|last| {
                last.bottom() + padding.top + padding.bottom >= viewport.bottom()
            });
        Some(Top {
            oldest: self.rows.window().id(0).cloned(),
            is_near: self.height_above() <= viewport.size.height * VIEWPORTS_AHEAD,
            is_filled,
        })
    }

    /// How far the top of the list is above the viewport; exact near it, else judged by the rows on screen.
    fn height_above(&self) -> Pixels {
        let measured = -self.list.scroll_px_offset_for_scrollbar().y;
        // The list measures this far above the viewport, so less means that nothing is unmeasured.
        if measured < px(OVERDRAW) {
            return measured;
        }
        let first = self.list.logical_scroll_top().item_ix;
        let viewport = self.list.viewport_bounds();
        let on_screen = (first..self.rows.len())
            .map_while(|position| self.list.bounds_for_item(position))
            .take_while(|row| row.top() < viewport.bottom());
        let (rows, height) = on_screen.fold((0.0, px(0.0)), |(rows, height), row| {
            (rows + 1.0, height + row.size.height)
        });
        if rows == 0.0 {
            return measured;
        }
        measured.max(height * (first as f32 / rows))
    }
}

/// Loads older messages when the layout calls for them. It draws nothing; place it after the rows.
pub(crate) fn load_ahead(
    thread_id: &str,
    view: &Entity<ChatView>,
    cx: &Context<DesktopSession>,
) -> impl IntoElement + use<> {
    let (session, view) = (cx.entity(), view.clone());
    let thread_id = SharedString::from(thread_id.to_owned());
    canvas(
        move |_, _, cx| {
            let held = session.read(cx);
            let due = held.due_older_request(&thread_id);
            let status = held.older_status(&thread_id);
            let step = view.update(cx, |view, _| view.start_step(&status));
            let trigger = match step {
                StartStep::Nothing => {
                    let can_load = status == OlderStatus::More;
                    view.update(cx, |view, _| view.older_trigger(can_load))
                }
                StartStep::Load => Some(OlderTrigger::Fill),
                StartStep::GiveUp => {
                    let view = view.clone();
                    cx.defer(move |cx| view.update(cx, ChatView::give_up_on_start));
                    None
                }
            };
            if let Some(trigger) = due.or(trigger) {
                // A change made while gpui draws would not be drawn.
                cx.defer(move |cx| {
                    session.update(cx, |session, cx| {
                        session.request_older(&thread_id, trigger, cx);
                    });
                });
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size_0()
}

#[cfg(test)]
#[path = "older_tests.rs"]
mod tests;
