//! Pull request actions and data.

use gpui::Context;

use super::DesktopSession;
use crate::v1;

impl DesktopSession {
    pub fn toggle_watch_pr(&mut self, pr_id: &str, cx: &mut Context<Self>) {
        let watched = self.snapshot.prs.get(pr_id).is_some_and(|pr| pr.watched);
        let next = !watched;
        let rpc = self.store.watch_pr(pr_id, next);
        self.run_receipt_with_toast(
            "watch PR",
            rpc,
            Some("PR watch preference saved locally"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn approve_pr(&mut self, pr_id: &str, head_sha: &str, cx: &mut Context<Self>) {
        let rpc = self.store.approve_pr(pr_id, head_sha);
        self.run_receipt_with_toast(
            "approve PR",
            rpc,
            Some("PR approval recorded locally"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn pr_guide(&self, pr_id: &str) -> Vec<&v1::GuideEntry> {
        self.snapshot.pr_guide(pr_id)
    }

    pub fn is_pr_guide_stale(&self, pr_id: &str) -> bool {
        self.snapshot.is_pr_guide_stale(pr_id)
    }

    pub fn pr_checks(&self, pr_id: &str) -> Vec<&v1::PrCheck> {
        self.snapshot.pr_checks(pr_id)
    }

    pub fn pr_threads(&self, pr_id: &str) -> Vec<&v1::ReviewThread> {
        self.snapshot.pr_threads(pr_id)
    }

    pub fn pr_changes(&self, pr_id: &str) -> Vec<&v1::ChangedFile> {
        self.snapshot.pr_changes(pr_id)
    }

    pub fn pr_hunks(&self, file_id: &str) -> Vec<&v1::Hunk> {
        self.snapshot.pr_hunks(file_id)
    }

}
