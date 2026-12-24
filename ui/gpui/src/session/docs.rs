//! Docs: which project they open for, and recording the commit a doc was checked against.

use gpui::Context;

use super::DesktopSession;
use crate::projects_cache::cached_projects_for_env;

/// The project whose docs open: the active thread's, or else the first one known.
pub fn active_docs_project_id(session: &DesktopSession) -> Option<String> {
    if let Some(id) = session
        .active_mission()
        .map(|m| m.project_id.trim())
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    if let Some(id) = session
        .snapshot
        .missions
        .values()
        .map(|m| m.project_id.trim())
        .find(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    cached_projects_for_env(&session.snapshot.environment_id)
        .into_iter()
        .filter_map(|p| p.r#ref.map(|r| r.id))
        .find(|id| !id.trim().is_empty())
}

impl DesktopSession {
    pub fn docs_mark_verified(
        &mut self,
        project_id: &str,
        doc_id: &str,
        commit: &str,
        cx: &mut Context<Self>,
    ) {
        self.docs_mark_verified_then(project_id, doc_id, commit, cx, |_, _, _| {});
    }

    /// `on_done` gets the refusal, which is also recorded as the session's last error.
    pub fn docs_mark_verified_then(
        &mut self,
        project_id: &str,
        doc_id: &str,
        commit: &str,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let rpc = self.store.docs_mark_verified(project_id, doc_id, commit);
        self.run_receipt_with_result("verify doc", rpc, cx, move |session, result, cx| {
            on_done(session, result.map(|_| ()), cx);
        });
    }
}
