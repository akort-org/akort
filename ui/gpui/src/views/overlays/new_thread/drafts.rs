//! Drafts whose launch failed after their popover closed, each tied to its project.

use gpui::Context;

use super::{NewThreadState, ThreadMode, new_thread_input};
use crate::v1;
use crate::views::overlays::OverlayUiStore;
use akort_ui_session::session::DesktopSession;
use akort_ui_session::worktree_offer::WorktreeForm;

#[derive(Clone)]
pub(super) struct ThreadDraft {
    pub(super) prompt: String,
    pub(super) project_id: Option<String>,
    /// What the owner picked, if anything.
    pub(super) worktree: Option<v1::WorktreePolicy>,
    pub(super) env_index: usize,
    pub(super) route_index: usize,
    pub(super) effort: Option<String>,
    pub(super) mode: ThreadMode,
    pub(super) folders: Vec<String>,
}

impl NewThreadState {
    pub(super) fn select(&mut self, draft: ThreadDraft) {
        self.selected_project_id = draft.project_id;
        self.worktree = WorktreeForm::with_choice(draft.worktree);
        self.env_index = draft.env_index;
        self.route_index = draft.route_index;
        self.effort = draft.effort;
        self.mode = draft.mode;
        self.selected_folders = draft.folders;
        self.error = None;
    }

    /// The latest failed draft of `project`, or of any project when the form names none.
    pub(super) fn take_failed_draft(&mut self, project: Option<&str>) -> Option<ThreadDraft> {
        let index = self
            .failed_drafts
            .iter()
            .rposition(|draft| project.is_none() || draft.project_id.as_deref() == project)?;
        Some(self.failed_drafts.remove(index))
    }
}

/// Puts a failed draft back: into a blank open popover of its project, else into the next one.
pub(super) fn keep_failed_draft(draft: ThreadDraft, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let input = new_thread_input(cx);
    let blank = input.read(cx).text().trim().is_empty();
    let prompt = draft.prompt.clone();
    let store = cx.default_global::<OverlayUiStore>();
    let state = &mut store.sessions.entry(session_id).or_default().new_thread;
    let same_project = state.selected_project_id == draft.project_id;
    if state.was_open && same_project && blank {
        state.select(draft);
        input.update(cx, |i, cx| i.sync_external(&prompt, cx));
    } else {
        state.failed_drafts.push(draft);
    }
    cx.notify();
}
