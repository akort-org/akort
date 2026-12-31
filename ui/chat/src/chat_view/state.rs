//! What the reader did inside rows, kept while the rows are off screen.

use std::collections::{HashMap, HashSet};

use akort_client::ThreadWindow;
use gpui::{ScrollHandle, SharedString};

use super::view::ChatView;
use crate::agent_chat::selectable_text::ActiveAssistantSelection;

/// A code or diff block that scrolls sideways.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[doc(hidden)]
pub struct CodeBlock {
    /// The message's key in the thread's window.
    #[doc(hidden)]
    pub item: SharedString,
    /// Its place among the blocks of that message.
    #[doc(hidden)]
    pub block: usize,
}

#[derive(Default)]
pub(super) struct ReaderState {
    pub(super) selection: Option<ActiveAssistantSelection>,
    code: HashMap<CodeBlock, ScrollHandle>,
    /// Tool rows that show their input and output, by the message's key.
    open_tools: HashSet<SharedString>,
}

impl ReaderState {
    pub(super) fn code_scroll(&mut self, block: CodeBlock) -> ScrollHandle {
        self.code.entry(block).or_default().clone()
    }

    /// Forgets blocks and open rows of messages that left the window; a selection keeps its text.
    pub(super) fn retain_loaded(&mut self, window: &ThreadWindow) {
        self.code
            .retain(|block, _| window.index_of(&block.item).is_some());
        self.open_tools
            .retain(|item| window.index_of(item).is_some());
    }
}

impl ChatView {
    /// Whether the tool row of this message shows its input and output.
    pub(crate) fn is_tool_open(&self, item: &str) -> bool {
        self.reader.open_tools.contains(item)
    }

    /// Opens or closes a tool row; the caller reports the new height.
    pub(crate) fn toggle_tool(&mut self, item: &SharedString) {
        let open = &mut self.reader.open_tools;
        if !open.remove(item) {
            open.insert(item.clone());
        }
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
