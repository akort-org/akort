//! What the reader did inside rows, kept while the rows are off screen.

use std::collections::HashMap;

use akort_client::ThreadWindow;
use gpui::{ScrollHandle, SharedString};

use crate::views::agent_chat::selectable_text::ActiveAssistantSelection;

/// A code or diff block that scrolls sideways.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CodeBlock {
    /// The message's key in the thread's window.
    pub(crate) item: SharedString,
    /// Its place among the blocks of that message.
    pub(crate) block: usize,
}

#[derive(Default)]
pub(super) struct ReaderState {
    pub(super) selection: Option<ActiveAssistantSelection>,
    code: HashMap<CodeBlock, ScrollHandle>,
}

impl ReaderState {
    pub(super) fn code_scroll(&mut self, block: CodeBlock) -> ScrollHandle {
        self.code.entry(block).or_default().clone()
    }

    /// Forgets blocks of messages that left the window; a selection keeps its text.
    pub(super) fn retain_loaded(&mut self, window: &ThreadWindow) {
        self.code
            .retain(|block, _| window.index_of(&block.item).is_some());
    }

    #[cfg(test)]
    pub(super) fn code_blocks(&self) -> usize {
        self.code.len()
    }
}
