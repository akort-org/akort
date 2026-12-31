//! Moving between agent chats inside the window that shows them, and Back.

use gpui::{Context, WindowId};

use super::{AgentTarget, DesktopSession};
use crate::chat_back::BackList;

impl DesktopSession {
    /// The chat a popped-out chat window shows; `None` for every other window.
    pub fn popout_target(&self, window_id: WindowId) -> Option<&AgentTarget> {
        self.popout_targets.target(window_id)
    }

    /// A popped-out chat window opened with `target`.
    pub fn open_popout_chat(&mut self, window_id: WindowId, target: AgentTarget) {
        self.popout_targets.open(window_id, target);
    }

    pub fn close_popout_chat(&mut self, window_id: WindowId) {
        self.popout_targets.close(window_id);
    }

    /// Opens an agent from a chat, in the window of that chat; `false` when the agent is unknown.
    pub fn open_agent_from_chat(
        &mut self,
        window_id: Option<WindowId>,
        agent_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.resolve_agent_target(agent_id) else {
            tracing::warn!(
                code = "chat_agent_unknown",
                agent_id,
                "the agent of this link is not loaded; its chat stays closed"
            );
            return false;
        };
        self.show_chat(window_id, target, cx);
        true
    }

    /// Whether Back has a chat to return to in this window.
    pub fn can_go_back(&self, window_id: Option<WindowId>) -> bool {
        let popout = window_id.and_then(|id| self.popout_targets.back(id));
        popout
            .unwrap_or(&self.chat_back)
            .leads_back(self.shown_agent(window_id), |id| {
                self.resolve_agent_target(id)
            })
    }

    /// Returns to the chat this window showed before; `false` when there is none.
    pub fn go_back(&mut self, window_id: Option<WindowId>, cx: &mut Context<Self>) -> bool {
        // Taken out, so that the chat Back leaves is not noted as one to return to.
        let mut back = std::mem::take(self.back_list(window_id));
        let target = back.pop(self.shown_agent(window_id), |id| {
            self.resolve_agent_target(id)
        });
        let found = target.is_some();
        if let Some(target) = target {
            self.show_chat(window_id, target, cx);
        }
        *self.back_list(window_id) = back;
        found
    }

    pub(super) fn show_chat(
        &mut self,
        window_id: Option<WindowId>,
        target: AgentTarget,
        cx: &mut Context<Self>,
    ) {
        if window_id.is_some_and(|id| self.popout_targets.show(id, &target)) {
            cx.notify();
        } else {
            self.open_agent_inline(target, cx);
        }
    }

    fn shown_agent(&self, window_id: Option<WindowId>) -> Option<&str> {
        window_id
            .and_then(|id| self.popout_targets.target(id))
            .or(self.inline_agent.as_ref())
            .map(|target| target.agent_id.as_str())
    }

    fn back_list(&mut self, window_id: Option<WindowId>) -> &mut BackList {
        match window_id.and_then(|id| self.popout_targets.back_mut(id)) {
            Some(back) => back,
            None => &mut self.chat_back,
        }
    }
}
