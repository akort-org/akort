//! Docs: recording the commit a doc was checked against.

use gpui::Context;

use super::{DesktopSession, failures::Failure};

impl DesktopSession {
    pub fn docs_mark_verified(
        &mut self,
        project_id: &str,
        doc_id: &str,
        commit: &str,
        cx: &mut Context<Self>,
    ) {
        self.docs_mark_verified_then(
            project_id,
            doc_id,
            commit,
            |message| Failure::action(message, None),
            cx,
            |_, _, _| {},
        );
    }

    /// `on_done` gets the refusal, which is also recorded as the session's last error.
    pub fn docs_mark_verified_then(
        &mut self,
        project_id: &str,
        doc_id: &str,
        commit: &str,
        make_failure: impl FnOnce(String) -> Failure + 'static,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let rpc = self.store.docs_mark_verified(project_id, doc_id, commit);
        self.run_receipt_with_result(
            "verify doc",
            rpc,
            make_failure,
            cx,
            move |session, result, cx| {
                on_done(session, result.map(|_| ()), cx);
            },
        );
    }
}
