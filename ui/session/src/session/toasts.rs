//! Toasts: showing, auto-dismissing, and their undo actions.

use std::collections::HashMap;
use std::ops::Deref;
use std::time::{Duration, Instant};

use gpui::{Context, SharedString};

use super::{DesktopSession, Failure, ToastItem, ToastKind, ToastUndoAction};

#[cfg(test)]
mod tests;

/// Readable everywhere as a slice, writable only inside this module; no `Default`, or `mem::take` could empty it.
#[derive(Debug)]
pub struct Toasts(Vec<ToastItem>);

impl Toasts {
    pub(super) fn new() -> Self {
        Self(Vec::new())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl Deref for Toasts {
    type Target = [ToastItem];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

const TOAST_INFO_MS: u64 = 3_500;
const TOAST_UNDO_MS: u64 = 5_000;
const TOAST_ERROR_MS: u64 = 8_000;
const MAX_VISIBLE_TOASTS: usize = 5;
/// The limit under the pointer, where a toast is dropped only to stop a flood.
const MAX_HELD_TOASTS: usize = 20;

/// How long a toast still stays; only the task of the newest generation may remove it.
struct ToastTimer {
    generation: u64,
    since: Instant,
    left: Duration,
}

/// When toasts leave by themselves. While the pointer is on them, none does.
#[derive(Default)]
pub(super) struct ToastTimers {
    by_toast: HashMap<u64, ToastTimer>,
    /// The pointer is over the stack, on a toast or between two.
    stack_hovered: bool,
}

impl ToastTimers {
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn clear_for_test(&mut self) {
        self.by_toast.clear();
        self.stack_hovered = false;
    }
}

const fn full_time(kind: ToastKind) -> Duration {
    Duration::from_millis(match kind {
        ToastKind::Info => TOAST_INFO_MS,
        ToastKind::Undo => TOAST_UNDO_MS,
        ToastKind::Error => TOAST_ERROR_MS,
    })
}

impl DesktopSession {
    pub(super) fn push_toast(
        &mut self,
        kind: ToastKind,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        action_label: Option<SharedString>,
        undo: Option<ToastUndoAction>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.next_toast_id += 1;
        let id = self.next_toast_id;
        self.toasts.0.push(ToastItem {
            id,
            kind,
            title: title.into(),
            detail,
            action_label,
            undo,
            hovered: false,
        });
        let timer = ToastTimer {
            generation: 0,
            since: cx.background_executor().now(),
            left: full_time(kind),
        };
        self.toast_timers.by_toast.insert(id, timer);
        self.drop_surplus_toasts();
        if !self.toasts_held() {
            self.start_toast_timer(id, cx);
        }
        cx.notify();
        id
    }

    pub fn push_info_toast(
        &mut self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(ToastKind::Info, title, detail, None, None, cx)
    }

    /// Shorthand for `report_failure(Failure::action(…))`.
    pub fn push_error_toast(
        &mut self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let title: SharedString = title.into();
        let detail = detail.map(|detail| detail.to_string());
        self.report_failure(Failure::action(title.to_string(), detail), cx);
    }

    pub fn push_undo_toast(
        &mut self,
        title: impl Into<SharedString>,
        action_label: impl Into<SharedString>,
        undo: ToastUndoAction,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(
            ToastKind::Undo,
            title,
            None,
            Some(action_label.into()),
            Some(undo),
            cx,
        )
    }

    /// Whether the pointer is over the stack of toasts, also between two of them.
    pub fn is_toast_stack_hovered(&self) -> bool {
        self.toast_timers.stack_hovered
    }

    fn toasts_held(&self) -> bool {
        self.toast_timers.stack_hovered || self.toasts.iter().any(|t| t.hovered)
    }

    /// Drops the oldest toasts over the limit, but none under the pointer.
    fn drop_surplus_toasts(&mut self) {
        let limit = if self.toasts_held() {
            MAX_HELD_TOASTS
        } else {
            MAX_VISIBLE_TOASTS
        };
        while self.toasts.len() > limit {
            let oldest = self.toasts.iter().position(|t| !t.hovered);
            let removed = self.toasts.0.remove(oldest.unwrap_or(0));
            self.toast_timers.by_toast.remove(&removed.id);
        }
    }

    fn start_toast_timer(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(timer) = self.toast_timers.by_toast.get_mut(&id) else {
            return;
        };
        timer.generation += 1;
        timer.since = cx.background_executor().now();
        let (generation, left) = (timer.generation, timer.left);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(left).await;
            this.update(cx, |session, cx| {
                let timer = session.toast_timers.by_toast.get(&id);
                if timer.is_some_and(|timer| timer.generation == generation) {
                    session.dismiss_toast(id, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Makes a change that may begin or end the hold: it stops all timers, or lets them go on and drops the surplus.
    fn change_toasts<T>(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let was_held = self.toasts_held();
        let changed = change(self);
        if self.toasts.is_empty() {
            self.toast_timers.stack_hovered = false;
        }
        match (was_held, self.toasts_held()) {
            (false, true) => {
                let now = cx.background_executor().now();
                for timer in self.toast_timers.by_toast.values_mut() {
                    timer.generation += 1;
                    let shown = now.saturating_duration_since(timer.since);
                    timer.left = timer.left.saturating_sub(shown);
                }
            }
            (true, false) => {
                self.drop_surplus_toasts();
                let ids: Vec<u64> = self.toasts.iter().map(|t| t.id).collect();
                for id in ids {
                    self.start_toast_timer(id, cx);
                }
            }
            _ => {}
        }
        changed
    }

    fn remove_toast(&mut self, id: u64, cx: &mut Context<Self>) -> Option<ToastItem> {
        let at = self.toasts.iter().position(|t| t.id == id)?;
        let removed = self.change_toasts(cx, |s| {
            s.toast_timers.by_toast.remove(&id);
            s.toasts.0.remove(at)
        });
        cx.notify();
        Some(removed)
    }

    pub fn dismiss_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        self.remove_toast(id, cx);
    }

    /// The pointer came onto the toast or left it. Apart from errors, it then gets its full time again.
    pub fn set_toast_hovered(&mut self, id: u64, hovered: bool, cx: &mut Context<Self>) {
        let Some(at) = self.toasts.iter().position(|t| t.id == id) else {
            return;
        };
        if self.toasts[at].hovered == hovered {
            return;
        }
        self.change_toasts(cx, |s| s.toasts.0[at].hovered = hovered);
        if hovered
            && self.toasts[at].kind != ToastKind::Error
            && let Some(timer) = self.toast_timers.by_toast.get_mut(&id)
        {
            timer.left = full_time(self.toasts[at].kind);
        }
        cx.notify();
    }

    pub fn set_toast_stack_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.toast_timers.stack_hovered != hovered {
            self.change_toasts(cx, |s| s.toast_timers.stack_hovered = hovered);
            cx.notify();
        }
    }

    /// Lets every toast go on, wherever the pointer was last seen; for a window that is no longer in use.
    pub fn release_toasts(&mut self, cx: &mut Context<Self>) {
        if self.toasts_held() {
            self.change_toasts(cx, |s| {
                s.toast_timers.stack_hovered = false;
                for toast in &mut s.toasts.0 {
                    toast.hovered = false;
                }
            });
            cx.notify();
        }
    }

    pub fn trigger_toast_action(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(toast) = self.remove_toast(id, cx) else {
            return;
        };
        if let Some(undo) = toast.undo {
            match undo {
                ToastUndoAction::CancelStagedHandoff { agent_id } => {
                    self.cancel_staged_handoff(&agent_id, cx);
                }
                ToastUndoAction::RepinGrid { agent_id } => {
                    let _ = self.pin_to_grid(&agent_id, cx);
                }
                ToastUndoAction::OpenThread { mission_id } => self.select_mission(mission_id, cx),
                ToastUndoAction::StopNewerWork(target) => self.stop_mission(target, cx),
            }
        }
        cx.notify();
    }
}
