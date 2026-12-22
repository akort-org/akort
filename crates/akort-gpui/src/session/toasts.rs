//! Toasts: showing, auto-dismissing, and their undo actions.

use std::time::Duration;

use gpui::{Context, SharedString};

use super::{DesktopSession, ToastItem, ToastKind, ToastUndoAction};

const TOAST_INFO_MS: u64 = 3_500;
const TOAST_UNDO_MS: u64 = 5_000;
const MAX_VISIBLE_TOASTS: usize = 5;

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

    pub fn push_error_toast(
        &mut self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(ToastKind::Error, title, detail, None, None, None, cx)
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
            ToastKind::Error => return,
        };
        let entry = self.toast_timer_gen.entry(id).or_insert(0);
        *entry += 1;
        let generation = *entry;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(duration_ms))
                .await;
            this.update(cx, |session, cx| {
                if session.toast_timer_gen.get(&id).copied() != Some(generation) {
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
            let entry = self.toast_timer_gen.entry(id).or_insert(0);
            *entry += 1;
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
                ToastUndoAction::ReconnectAccount {
                    harness_key,
                    account_id,
                    pool_key,
                } => {
                    self.reconnect_account(&harness_key, &account_id, pool_key, cx);
                }
                ToastUndoAction::OpenThread { mission_id } => self.select_mission(mission_id, cx),
            }
        }
        cx.notify();
    }
}
