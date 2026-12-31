//! Which rows were on screen, and what follows: read marks, held-back toasts and banners.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use gpui::{Bounds, Context, Pixels, point, px, size};

use super::{DesktopSession, DeviceLogEntry, ExposedRows, SessionEvent, ToastKind};
use crate::command_center::{EventKey, RecentQuery, recent};
use crate::v1;

mod marks;
#[cfg(test)]
mod tests;

use marks::MarksSync;

const HOLD_TOAST: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecentSurface {
    Drawer,
    Page,
}

/// The Recent list as last painted, in window coordinates; tells where a new row would land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentOnScreen {
    pub surface: RecentSurface,
    pub query: RecentQuery,
    /// The place of the first event row; `None` when the list drew no row.
    pub first_row: Option<Bounds<Pixels>>,
    /// From the top of one row to the top of the next.
    pub row_stride: Pixels,
    /// The scroll area inside every clip around it.
    pub visible: Option<Bounds<Pixels>>,
    /// Banners and toasts, which may lie over rows.
    pub covers: Vec<Bounds<Pixels>>,
    pub window_active: bool,
    /// A dialog or another layer lies over the whole list.
    pub covered: bool,
    /// The list is still coming into view; none of its rows counts before a frame without this.
    pub arriving: bool,
}

impl RecentOnScreen {
    /// Whether the row at `index` is on screen, or will be once an arriving list stands, in an uncovered list of the active window.
    fn shows_row(&self, index: usize) -> bool {
        let (Some(first), Some(visible)) = (self.first_row, self.visible) else {
            return false;
        };
        let down = point(px(0.0), self.row_stride * index as f32);
        self.window_active && !self.covered && is_row_on_screen(first + down, visible, &self.covers)
    }
}

/// The one rule for a row being on screen: half of its area is inside `visible` and under none of `covers`.
pub fn is_row_on_screen(
    row: Bounds<Pixels>,
    visible: Bounds<Pixels>,
    covers: &[Bounds<Pixels>],
) -> bool {
    let row_area = area(row);
    row_area > 0.0 && uncovered_area(row.intersect(&visible), covers) * 2.0 >= row_area
}

fn area(bounds: Bounds<Pixels>) -> f32 {
    f32::from(bounds.size.width).max(0.0) * f32::from(bounds.size.height).max(0.0)
}

/// The area of `place` outside every cover; what several covers share counts once.
fn uncovered_area(place: Bounds<Pixels>, covers: &[Bounds<Pixels>]) -> f32 {
    let Some((cover, others)) = covers.split_first().filter(|_| area(place) > 0.0) else {
        return area(place);
    };
    let hidden = place.intersect(cover);
    if area(hidden) <= 0.0 {
        return uncovered_area(place, others);
    }
    let between =
        |left, top, right, bottom| Bounds::new(point(left, top), size(right - left, bottom - top));
    let around = [
        between(place.left(), place.top(), place.right(), hidden.top()),
        between(place.left(), hidden.bottom(), place.right(), place.bottom()),
        between(place.left(), hidden.top(), hidden.left(), hidden.bottom()),
        between(hidden.right(), hidden.top(), place.right(), hidden.bottom()),
    ];
    around
        .into_iter()
        .map(|part| uncovered_area(part, others))
        .sum()
}

/// Failures that were never on screen when `clear_recent` asked about them; the second click hands them back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnseenFailures(BTreeSet<EventKey>);

impl UnseenFailures {
    /// The number for the button's label.
    pub fn count(&self) -> usize {
        self.0.len()
    }
}

/// An error whose own row should be painted next; it becomes a toast if it is not.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldToast {
    token: u64,
    row: u64,
    title: String,
    detail: Option<String>,
}

/// State of the last painted frame that only this module changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExposureState {
    recent: Option<RecentOnScreen>,
    held: Vec<HeldToast>,
    next_token: u64,
    /// Log rows by the toast that tells the same failure.
    toast_rows: BTreeMap<u64, u64>,
    marks: MarksSync,
}

impl ExposureState {
    /// The failure of log row `earlier` was reported again as row `now`.
    pub(super) fn follow_row(&mut self, earlier: u64, now: u64) {
        let held = self.held.iter_mut().map(|held| &mut held.row);
        for row in held.chain(self.toast_rows.values_mut()) {
            if *row == earlier {
                *row = now;
            }
        }
    }
}

// Toasts of failures.
impl DesktopSession {
    /// Whether log row `row` lands where the Recent list on screen shows it.
    pub(super) fn lands_on_screen(&self, row: u64) -> bool {
        let Some(list) = &self.center.exposure.recent else {
            return false;
        };
        let key = EventKey::Device(row);
        recent::items(self, &list.query)
            .iter()
            .position(|item| item.keys.contains(&key))
            .is_some_and(|index| list.shows_row(index))
    }

    /// Waits for the next painted frame to show the row, at most `HOLD_TOAST` from its first occurrence.
    pub(super) fn hold_failure_toast(
        &mut self,
        row: u64,
        title: String,
        detail: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let exposure = &mut self.center.exposure;
        if exposure.held.iter().any(|held| held.row == row) {
            return;
        }
        exposure.next_token += 1;
        let token = exposure.next_token;
        exposure.held.push(HeldToast {
            token,
            row,
            title,
            detail,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOLD_TOAST).await;
            this.update(cx, |session, cx| {
                let held = &mut session.center.exposure.held;
                if let Some(at) = held.iter().position(|held| held.token == token) {
                    let held = held.remove(at);
                    session.show_failure_toast(Some(held.row), held.title, held.detail, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Shows the toast of a failure in place of an earlier one about the same log row.
    pub(super) fn show_failure_toast(
        &mut self,
        row: Option<u64>,
        title: String,
        detail: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = row {
            self.drop_failure_toasts(row, cx);
        }
        let detail = detail.map(Into::into);
        let toast = self.push_toast(ToastKind::Error, title, detail, None, None, None, cx);
        let shown = &self.toasts;
        let toast_rows = &mut self.center.exposure.toast_rows;
        toast_rows.retain(|id, _| shown.iter().any(|toast| toast.id == *id));
        if let Some(row) = row {
            toast_rows.insert(toast, row);
        }
    }

    /// Takes back every toast about log row `row`, shown or held.
    pub(super) fn drop_failure_toasts(&mut self, row: u64, cx: &mut Context<Self>) {
        let exposure = &mut self.center.exposure;
        exposure.held.retain(|held| held.row != row);
        let toasts: Vec<u64> = exposure
            .toast_rows
            .extract_if(.., |_, of| *of == row)
            .map(|(toast, _)| toast)
            .collect();
        for toast in toasts {
            self.dismiss_toast(toast, cx);
        }
    }

    /// Shows each held toast whose row the frame did not have on screen.
    fn settle_held_toasts(&mut self, rows: &ExposedRows, cx: &mut Context<Self>) {
        // The frame that decides is still to come; a hidden list never has one.
        let waits = |list: &RecentOnScreen| list.arriving && list.window_active && !list.covered;
        if self.center.exposure.recent.as_ref().is_some_and(waits) {
            return;
        }
        for held in std::mem::take(&mut self.center.exposure.held) {
            if !rows.events.contains(&EventKey::Device(held.row)) {
                self.show_failure_toast(Some(held.row), held.title, held.detail, cx);
            }
        }
    }
}

// What views report, and what the user does to rows.
impl DesktopSession {
    /// Views call this after each frame that changed the list, before `note_exposed` of that frame.
    pub fn set_recent_on_screen(&mut self, list: RecentOnScreen) {
        self.center.exposure.recent = Some(list);
    }

    /// The drawer or page closed: its rows are no longer on screen, and changed marks are written now.
    pub fn clear_recent_on_screen(&mut self, surface: RecentSurface, cx: &mut Context<Self>) {
        let other_is_open = self
            .center
            .exposure
            .recent
            .as_ref()
            .is_some_and(|list| list.surface != surface);
        if !other_is_open {
            self.center.exposure.recent = None;
            let none = ExposedRows::default();
            self.settle_held_toasts(&none, cx);
            if self.center.exposed != none {
                self.center.exposed = none;
                cx.notify();
            }
        }
        self.write_marks(cx);
    }

    /// Takes in the rows a painted frame had on screen, uncovered and in an active window: they are read, and their banners seen.
    pub fn note_exposed(&mut self, rows: ExposedRows, cx: &mut Context<Self>) {
        self.settle_held_toasts(&rows, cx);
        let mut is_news = rows.requests != self.center.exposed.requests;
        for id in &rows.requests {
            is_news |= self.note_banner_seen(id);
        }
        let (mut marked, mut read_log) = (false, false);
        for key in &rows.events {
            match key {
                EventKey::Host(id) => {
                    let marks = &self.center.marks;
                    if self.snapshot.activity.rows.contains_key(id)
                        && !marks.is_dismissed(id)
                        && !marks.is_read(id)
                    {
                        Arc::make_mut(&mut self.center.marks)
                            .read
                            .insert(id.clone());
                        marked = true;
                    }
                }
                EventKey::Device(id) => {
                    let is_seen_now = |entry: &DeviceLogEntry| entry.id == *id && entry.unread;
                    if let Some(at) = self.center.log.iter().position(is_seen_now) {
                        Arc::make_mut(&mut self.center.log)[at].unread = false;
                        read_log = true;
                    }
                }
            }
        }
        self.center.exposed = rows;
        if marked {
            self.marks_changed(cx);
        }
        if is_news {
            cx.notify();
        } else if marked || read_log {
            // Not a notify, which a chat answers with a repaint.
            cx.emit(SessionEvent::StoreChanged);
        }
    }

    /// Returns whether a banner that could still show was hidden.
    fn note_banner_seen(&mut self, id: &str) -> bool {
        if self.snapshot.recovery_batches.contains_key(id) {
            return self.center.seen_recoveries.insert(id.to_owned());
        }
        let is_banner = self.snapshot.requests.get(id).is_some_and(|request| {
            matches!(
                &request.body,
                Some(v1::owner_request::Body::ActionPrompt(prompt))
                    if prompt.surface == Some(v1::PromptSurface::Banner as i32)
            )
        });
        is_banner && self.dismissed_action_prompt_overlays.insert(id.to_owned())
    }

    /// Dismisses one row of Recent; a folded row passes all its keys.
    pub fn dismiss_event(&mut self, keys: &[EventKey], cx: &mut Context<Self>) {
        let hosts = keys.iter().filter_map(|key| match key {
            EventKey::Host(id) => Some(id.clone()),
            EventKey::Device(_) => None,
        });
        self.dismiss_journal_rows(hosts.collect(), cx);
        self.remove_log_entries(|entry| keys.contains(&EventKey::Device(entry.id)), cx);
    }

    /// Empties Recent, unless a failure outside `confirmed` was never on screen; `Err` has all such failures to ask about.
    pub fn clear_recent(
        &mut self,
        confirmed: Option<&UnseenFailures>,
        cx: &mut Context<Self>,
    ) -> Result<(), UnseenFailures> {
        let unseen = recent::unread_failure_keys(self);
        if !unseen.is_empty() && confirmed.is_none_or(|asked| !unseen.is_subset(&asked.0)) {
            return Err(UnseenFailures(unseen));
        }
        self.dismiss_journal_rows(self.snapshot.activity.rows.keys().cloned().collect(), cx);
        self.remove_log_entries(|_| true, cx);
        Ok(())
    }

    fn dismiss_journal_rows(&mut self, mut ids: Vec<String>, cx: &mut Context<Self>) {
        let (rows, dismissed) = (&self.snapshot.activity.rows, &self.center.marks.dismissed);
        ids.retain(|id| rows.contains_key(id) && !dismissed.contains(id));
        if ids.is_empty() {
            return;
        }
        let marks = Arc::make_mut(&mut self.center.marks);
        for id in ids {
            marks.read.remove(&id);
            marks.dismissed.insert(id);
        }
        self.marks_changed(cx);
        cx.emit(SessionEvent::StoreChanged);
    }
}
