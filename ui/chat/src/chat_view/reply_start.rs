//! Loads the start of a reply whose first loaded rows wait for it, or gives up on it.

use gpui::Context;

use super::older::PAGES_BY_ITSELF;
use super::view::ChatView;
use akort_ui_session::session::older_pages::OlderStatus;

#[derive(Default)]
pub(super) struct StartLoad {
    /// Pages asked for since every reply had its start.
    pages: usize,
    /// The next sync shows the waiting rows as plain source.
    pub(super) is_given_up: bool,
}

/// What the waiting rows call for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StartStep {
    Nothing,
    Load,
    GiveUp,
}

impl ChatView {
    pub(super) fn start_step(&mut self, status: &OlderStatus) -> StartStep {
        let (is_waiting, has_source) = {
            let replies = self.rows.replies();
            (replies.waiting() > 0, replies.has_source())
        };
        if !is_waiting {
            if !has_source {
                self.start.pages = 0;
            }
            return StartStep::Nothing;
        }
        if !self.model.shows_tail() {
            return StartStep::Nothing;
        }
        match status {
            OlderStatus::Loading | OlderStatus::Waiting | OlderStatus::Unknown => {
                StartStep::Nothing
            }
            OlderStatus::More if self.start.pages < PAGES_BY_ITSELF => {
                self.start.pages += 1;
                StartStep::Load
            }
            OlderStatus::More | OlderStatus::Start | OlderStatus::Failed(_) => StartStep::GiveUp,
        }
    }

    pub(super) fn give_up_on_start(&mut self, cx: &mut Context<Self>) {
        self.start.is_given_up = true;
        cx.notify();
    }
}

#[cfg(test)]
#[path = "reply_start_tests.rs"]
mod tests;
