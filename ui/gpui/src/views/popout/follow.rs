//! Keeps a popped-out chat on the agent the session names for its window.

use gpui::{Context, KeyDownEvent, Window};

use super::{PopoutView, next_popout_interest_prefix, resolve_session_popout_agent_target};
use crate::views::overlays;
use akort_ui_session::session::PopoutSurface;

impl PopoutView {
    /// Opens the interests of the window's chat and closes those of the one before, once per change.
    pub(super) fn follow_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.key.surface, PopoutSurface::Agent) {
            return;
        }
        let window_id = window.window_handle().window_id();
        let session = self.session.read(cx);
        // The session's target stays when its agent goes away, so the chat stays readable.
        let target = session
            .popout_target(window_id)
            .cloned()
            .or_else(|| resolve_session_popout_agent_target(session, &self.key));
        let Some(target) = target.filter(|target| self.agent_target.as_ref() != Some(target))
        else {
            return;
        };
        let prefix = next_popout_interest_prefix();
        let opened = session.open_thread_interests(&prefix, &target.mission_id, &target.thread_id);
        match self.thread_interests.replace(opened) {
            Some((transcript_id, queue_id)) => {
                session.close_thread_interests(&transcript_id, &queue_id);
                window.set_window_title(&session.popout_title(&target.popout_key()));
                // The composer that had the focus is gone with its chat.
                self.focus.focus(window, cx);
            }
            None => {
                let target = target.clone();
                self.session
                    .update(cx, |s, _| s.open_popout_chat(window_id, target));
            }
        }
        self.agent_target = Some(target);
    }

    /// Handles Back before the composer sees the key.
    pub(super) fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let held = &ks.modifiers;
        let is_back = ks.key == "b" && held.shift && (held.control || held.platform) && !held.alt;
        if !is_back || !matches!(self.key.surface, PopoutSurface::Agent) {
            return;
        }
        cx.stop_propagation();
        let window_id = window.window_handle().window_id();
        let menu = self.session.read(cx).context_menu.as_ref();
        let is_covered = menu.is_some_and(|menu| menu.matches_window(window_id, false))
            || overlays::is_lightbox_open_for_window(Some(window_id), false, cx);
        if !is_covered && !event.is_held {
            self.session
                .update(cx, |s, cx| s.go_back(Some(window_id), cx));
        }
    }
}
