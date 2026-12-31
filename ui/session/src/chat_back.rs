//! The agent chats one window showed before, for Back.

use std::collections::VecDeque;

use crate::session::AgentTarget;

/// Chats kept; the oldest is dropped first.
const LIMIT: usize = 32;

/// Agent IDs, the last one left at the end; their threads are looked up again on the way back.
#[derive(Debug, Default)]
pub(crate) struct BackList(VecDeque<String>);

impl BackList {
    /// Notes the chat being left, if there was one.
    pub(crate) fn remember(&mut self, left: Option<&AgentTarget>) {
        let Some(left) = left else {
            return;
        };
        if self.0.back() == Some(&left.agent_id) {
            return;
        }
        if self.0.len() == LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(left.agent_id.clone());
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// Whether `pop` would find a chat.
    pub(crate) fn leads_back<T>(
        &self,
        current: Option<&str>,
        resolve: impl Fn(&str) -> Option<T>,
    ) -> bool {
        let mut ids = self.0.iter().rev();
        ids.any(|id| Some(id.as_str()) != current && resolve(id).is_some())
    }

    /// Takes the last chat that is not `current` and whose agent still exists.
    pub(crate) fn pop<T>(
        &mut self,
        current: Option<&str>,
        resolve: impl Fn(&str) -> Option<T>,
    ) -> Option<T> {
        while let Some(id) = self.0.pop_back() {
            if Some(id.as_str()) == current {
                continue;
            }
            if let Some(found) = resolve(&id) {
                return Some(found);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
