//! Which agent chat each popped-out chat window shows now, and the ones it showed before.

use std::collections::HashMap;

use gpui::WindowId;

use crate::chat_back::BackList;
use crate::session::AgentTarget;

#[derive(Debug)]
struct PopoutChat {
    target: AgentTarget,
    back: BackList,
}

#[derive(Debug, Default)]
pub(crate) struct PopoutTargets(HashMap<WindowId, PopoutChat>);

impl PopoutTargets {
    pub(crate) fn target(&self, window_id: WindowId) -> Option<&AgentTarget> {
        self.0.get(&window_id).map(|chat| &chat.target)
    }

    pub(crate) fn open(&mut self, window_id: WindowId, target: AgentTarget) {
        let back = BackList::default();
        self.0.insert(window_id, PopoutChat { target, back });
    }

    pub(crate) fn close(&mut self, window_id: WindowId) {
        self.0.remove(&window_id);
    }

    /// Changes the chat of a window and notes the one it leaves; `false` when the window has none.
    pub(crate) fn show(&mut self, window_id: WindowId, target: &AgentTarget) -> bool {
        let Some(chat) = self.0.get_mut(&window_id) else {
            return false;
        };
        if chat.target != *target {
            let left = std::mem::replace(&mut chat.target, target.clone());
            chat.back.remember(Some(&left));
        }
        true
    }

    pub(crate) fn back(&self, window_id: WindowId) -> Option<&BackList> {
        self.0.get(&window_id).map(|chat| &chat.back)
    }

    pub(crate) fn back_mut(&mut self, window_id: WindowId) -> Option<&mut BackList> {
        self.0.get_mut(&window_id).map(|chat| &mut chat.back)
    }
}
