//! What one pop-out window shows of the Tree and its pull requests, apart from the main window.

use crate::tree::{TreeCache, TreeViewState};
use akort_ui_session::session::PrSubTab;

/// Window-local view state; only this pop-out's handlers mutate it.
#[derive(Debug, Default)]
pub struct PopoutLocalState {
    pub mission_id: String,
    pub tree: TreeViewState,
    pub cache: TreeCache,
    pub selected_pr_id: String,
    pub pr_sub_tab: PrSubTab,
    pub pr_diff_open: bool,
}

impl PopoutLocalState {
    pub fn dismiss_local_layer(&mut self) -> bool {
        if self.pr_diff_open {
            self.pr_diff_open = false;
            if self.pr_sub_tab == PrSubTab::Changes {
                self.pr_sub_tab = PrSubTab::Overview;
            }
            return true;
        }
        self.tree.selected_agent_id.take().is_some()
    }
}
