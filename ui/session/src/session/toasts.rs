//! Toasts: showing, auto-dismissing, and their undo actions.

use std::time::{Duration, Instant};

use gpui::{Context, SharedString};

use super::{DesktopSession, Failure, ToastItem, ToastKind, ToastUndoAction};

const TOAST_INFO_MS: u64 = 3_500;
const TOAST_UNDO_MS: u64 = 5_000;
const TOAST_ERROR_MS: u64 = 8_000;
const MAX_VISIBLE_TOASTS: usize = 5;

/// When a toast leaves by itself; only the task of the newest generation may remove it.
pub(super) struct ToastTimer {
    generation: u64,
    since: Instant,
    left: Duration,
}

impl DesktopSession {
    #[allow(clippy::too_many_arguments)]
    pub fn push_toast(
        &mut self,
        kind: ToastKind,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        action_label: Option<SharedString>,
        undo: Option<ToastUndoAction>,
        retry_label: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.next_toast_id += 1;
        let id = self.next_toast_id;
        self.toasts.push(ToastItem {
            id,
            kind,
            title: title.into(),
            detail,
            action_label,
            undo,
            retry_label,
            hovered: false,
        });
        while self.toasts.len() > MAX_VISIBLE_TOASTS {
            let removed = self.toasts.remove(0);
            self.toast_timer_gen.remove(&removed.id);
        }
        self.schedule_toast_auto_dismiss(id, kind, cx);
        cx.notify();
        id
    }

    pub fn push_info_toast(
        &mut self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(ToastKind::Info, title, detail, None, None, None, cx)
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
            None,
            cx,
        )
    }

    fn schedule_toast_auto_dismiss(&mut self, id: u64, kind: ToastKind, cx: &mut Context<Self>) {
        let duration_ms = match kind {
            ToastKind::Info => TOAST_INFO_MS,
            ToastKind::Undo => TOAST_UNDO_MS,
            ToastKind::Error => TOAST_ERROR_MS,
        };
        let since = cx.background_executor().now();
        let timer = self.toast_timer_gen.entry(id).or_insert(ToastTimer {
            generation: 0,
            since,
            left: Duration::from_millis(duration_ms),
        });
        timer.generation += 1;
        timer.since = since;
        let (generation, left) = (timer.generation, timer.left);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(left).await;
            this.update(cx, |session, cx| {
                let timer = session.toast_timer_gen.get(&id);
                if timer.is_none_or(|timer| timer.generation != generation) {
                    return;
                }
                if session
                    .toasts
                    .iter()
                    .find(|t| t.id == id)
                    .is_some_and(|t| !t.hovered)
                {
                    session.toasts.retain(|t| t.id != id);
                    session.toast_timer_gen.remove(&id);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn dismiss_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        let before = self.toasts.len();
        self.toasts.retain(|t| t.id != id);
        self.toast_timer_gen.remove(&id);
        if self.toasts.len() != before {
            cx.notify();
        }
    }

    pub fn set_toast_hovered(&mut self, id: u64, hovered: bool, cx: &mut Context<Self>) {
        let Some(toast) = self.toasts.iter_mut().find(|t| t.id == id) else {
            return;
        };
        if toast.hovered == hovered {
            return;
        }
        toast.hovered = hovered;
        let kind = toast.kind;
        if hovered {
            let now = cx.background_executor().now();
            if let Some(timer) = self.toast_timer_gen.get_mut(&id) {
                timer.generation += 1;
                if kind == ToastKind::Error {
                    let shown = now.saturating_duration_since(timer.since);
                    timer.left = timer.left.saturating_sub(shown);
                }
            }
        } else {
            self.schedule_toast_auto_dismiss(id, kind, cx);
        }
        cx.notify();
    }

    pub fn trigger_toast_action(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.toasts.iter().position(|t| t.id == id) else {
            return;
        };
        let toast = self.toasts.remove(index);
        self.toast_timer_gen.remove(&id);
        if let Some(undo) = toast.undo {
            match undo {
                ToastUndoAction::CancelStagedHandoff { agent_id } => {
                    self.cancel_staged_handoff(&agent_id, cx);
                }
                ToastUndoAction::RepinGrid { agent_id } => {
                    let _ = self.pin_to_grid(&agent_id, cx);
                }
                ToastUndoAction::OpenThread { mission_id } => self.select_mission(mission_id, cx),
            }
        }
        cx.notify();
    }
}
